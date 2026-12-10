//! The MCP server's brain (ADR-0004): JSON-RPC messages in, results out. Transport, token
//! check and threading live in the shell; this module only knows the engine, so every tool
//! is testable without a socket. Protocol: MCP 2025-06-18, tools, prompts and resources,
//! stateless (no session ids). The one thing the server sends on its own is progress for a
//! long tool, and only to a request that asked for it with a progress token (#102).
//!
//! Tools come in two sets. Reading ones are always on. Writing ones (metadata, imports,
//! renames, moves, favorites, collections) only exist while "allow writes" is on; a client
//! that listed tools before the switch flipped gets a clear error, not a silent no-op.
//! Deleting ones (files, projects, duplicates, always to the trash) need the third switch on
//! top; every deleting or moving tool takes `dry_run`. `suggest_metadata` has a switch of
//! its own: it is the one tool that makes the app itself call out (ADR-0003), with the
//! user's key, and it never writes.

use crate::audit::{AuditEntry, AuditProject};
use crate::engine::{BatchUpdate, MoveFilesDest, PromoteItem, UpdateMetadata};
use crate::error::EngineError;
use crate::import::{ArchivePolicy, ImportAction, ImportProgress, ImportRequest, ImportRequestItem};
use crate::lock::SharedEngine;
use crate::model::{FileKind, ListQuery, MissingField, Project, SortKey};
use crate::settings::McpSettings;
use crate::Engine;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_TEXT_BYTES: u64 = 256 << 10;
const MAX_LIST: usize = 200;
const MAX_FOLDER_ENTRIES: usize = 500;

/// Something a tool changed, so the shell can tell the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Library { root_id: Option<String>, reason: String },
    Project(String),
}

/// What one JSON-RPC message produced: a response (none for notifications) and the changes
/// made on the way. A message whose answer needs a slow call that does not touch the engine
/// (the AI provider) comes back with `deferred` instead of a response: the shell releases
/// the engine lock first and then calls `finish`.
#[derive(Debug, Default)]
pub struct Outcome {
    pub response: Option<Value>,
    pub changes: Vec<Change>,
    pub deferred: Option<Deferred>,
}

impl Outcome {
    /// Runs the deferred part, if any, and returns the complete outcome.
    pub fn finish(mut self) -> Outcome {
        if let Some(d) = self.deferred.take() {
            self.response = Some((d.0)());
        }
        self
    }
}

/// The rest of a request, to run without the engine: returns the JSON-RPC response.
pub struct Deferred(Box<dyn FnOnce() -> Value + Send>);

impl std::fmt::Debug for Deferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Deferred")
    }
}

/// Reads the user's AI key for one provider; the engine never stores it (ADR-0003), the
/// shell keeps one per provider in the OS credential store.
pub type AiKey<'a> = &'a dyn Fn(crate::ai::AiProviderKind) -> std::result::Result<Option<String>, String>;

/// What the shell lends the protocol while one message runs.
#[derive(Default)]
pub struct Session<'a> {
    /// Without it `suggest_metadata` answers "no key", as if none were stored.
    pub ai_key: Option<AiKey<'a>>,
    /// Delivers a notification to the client while its request is still running. Without it
    /// long tools run silently, as they do for a client that sent no progress token.
    pub notify: Option<&'a mut dyn FnMut(Value)>,
    /// Shows an import an agent started in the window, like the window's own import does.
    /// Only `handle_shared` reports to it.
    pub import_progress: Option<&'a mut dyn FnMut(ImportProgress)>,
}

/// Whether a message asks for progress: a single `tools/call` carrying
/// `params._meta.progressToken`. The shell opens a stream for the answer only then.
pub fn wants_progress(message: &Value) -> bool {
    message.get("method").and_then(|m| m.as_str()) == Some("tools/call") && progress_token(message.get("params")).is_some()
}

fn progress_token(params: Option<&Value>) -> Option<Value> {
    params?
        .get("_meta")?
        .get("progressToken")
        .filter(|t| t.is_string() || t.is_number())
        .cloned()
}

/// Sends `notifications/progress` for one request (#102): only when the client sent a token
/// and the shell can deliver, never backwards, and not more often than a client can use.
struct Progress<'a, 'b> {
    token: Option<Value>,
    notify: Option<&'a mut (dyn FnMut(Value) + 'b)>,
    sent_at: Option<std::time::Instant>,
    sent: f64,
}

const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

impl<'a, 'b> Progress<'a, 'b> {
    fn new(token: Option<Value>, notify: Option<&'a mut (dyn FnMut(Value) + 'b)>) -> Progress<'a, 'b> {
        Progress {
            token,
            notify,
            sent_at: None,
            sent: f64::NEG_INFINITY,
        }
    }

    fn report(&mut self, progress: f64, total: Option<f64>, message: impl FnOnce() -> String) {
        let (Some(token), Some(notify)) = (&self.token, self.notify.as_mut()) else {
            return;
        };
        // the protocol wants the value to rise with every notification
        if progress <= self.sent {
            return;
        }
        let finished = total.is_some_and(|t| progress >= t);
        if !finished && self.sent_at.is_some_and(|t| t.elapsed() < PROGRESS_EVERY) {
            return;
        }
        let mut params = json!({ "progressToken": token, "progress": progress, "message": message() });
        if let Some(t) = total {
            params["total"] = json!(t);
        }
        notify(json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": params }));
        self.sent_at = Some(std::time::Instant::now());
        self.sent = progress;
    }

    /// An import, in items: once for copying and, when metadata follows, once more for that.
    fn importing(&mut self, req: &ImportRequest, p: &ImportProgress) {
        let items = req.items.len() as f64;
        let total = if req.apply_hints || req.fetch_pages { items * 2.0 } else { items };
        let done = if p.total == 0 {
            0.0
        } else {
            f64::from(p.index) / f64::from(p.total)
        };
        let (at, verb) = match p.phase.as_str() {
            "metadata" => (items + done * items, "Reading metadata for"),
            _ => (done * items, "Importing"),
        };
        self.report(at, Some(total), || format!("{verb} {} ({} of {})", p.name, p.index + 1, p.total));
    }

    /// The hashing step of duplicate detection, in files.
    fn hashing(&mut self, p: crate::engine::HashProgress) {
        if p.total > 0 {
            self.report(p.done as f64, Some(p.total as f64), || {
                format!("Hashing model files: {} of {}", p.done, p.total)
            });
        }
    }
}

/// The server's self-description for `initialize`.
pub fn server_info() -> Value {
    json!({ "name": "Meshkeep", "version": env!("CARGO_PKG_VERSION") })
}

const INSTRUCTIONS: &str = "Meshkeep is a local library of 3D-print projects (folders with model files and a project.yaml of metadata). \
Use search_projects with `missing` to find projects that lack creator, license, tags, description or a source link; get_project shows files, \
existing metadata and hints read from file names, readmes and shortcuts; read_project_file reads a readme; fetch_model_page reads the project's \
model page when the user allowed it. update_metadata writes project.yaml (only when writes are allowed). list_import_folder and analyze_import \
look at the folders the user opened for imports (downloads); execute_import creates projects from them. Prefer values you can back with a \
hint, a readme or a model page; leave a field alone rather than guess. Deleting tools, when the user allows them, only move to the trash; \
use dry_run first and tell the user what went. A packed project (`packed` in get_project) keeps its models inside a zip in its folder: its files \
are listed as `<archive>/<path>` and can be read, but not moved or deleted one by one; unpack_projects extracts them, pack_projects packs loose \
models, and execute_import with action `packed` adds a zip download without extracting it (smaller on disk, far fewer files to sync). \
Every project is also a resource (meshkeep://project/{id}, listed by resources/list): the same JSON as get_project, with its text files and its \
preview picture below it.";

/// Handles one message or a batch with nothing lent by a shell: what tests and simple hosts
/// use. See `handle_with`.
pub fn handle(engine: &mut Engine, message: &Value) -> Outcome {
    handle_with(engine, message, &mut Session::default())
}

/// Handles one message or a batch. Batches get a batch back; a batch of notifications gets
/// no response at all.
pub fn handle_with(engine: &mut Engine, message: &Value, session: &mut Session) -> Outcome {
    match message {
        Value::Array(items) => {
            let mut out = Outcome::default();
            let mut responses = Vec::new();
            if items.is_empty() {
                out.response = Some(error_response(Value::Null, -32600, "empty batch"));
                return out;
            }
            for item in items {
                // inside a batch the slow part runs in place: the answers have to stay in order
                let one = handle_one(engine, item, session).finish();
                if let Some(r) = one.response {
                    responses.push(r);
                }
                out.changes.extend(one.changes);
            }
            if !responses.is_empty() {
                out.response = Some(Value::Array(responses));
            }
            out
        }
        other => handle_one(engine, other, session),
    }
}

fn handle_one(engine: &mut Engine, message: &Value, session: &mut Session) -> Outcome {
    let id = message.get("id").cloned().filter(|v| !v.is_null());
    let Some(method) = message.get("method").and_then(|m| m.as_str()) else {
        return Outcome {
            response: Some(error_response(id.unwrap_or(Value::Null), -32600, "not a request: no method")),
            ..Default::default()
        };
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    // notifications carry no id and get no answer
    if method.starts_with("notifications/") {
        return Outcome::default();
    }
    let Some(id) = id else {
        return Outcome::default();
    };
    let mut changes = Vec::new();
    let result = match method {
        "initialize" => {
            // the libraries' own rules ride along, so an agent follows them without asking (#58)
            let conv = engine.conventions_summary();
            let instructions = if conv.is_empty() {
                INSTRUCTIONS.to_string()
            } else {
                format!("{INSTRUCTIONS}\n\n{conv}")
            };
            Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "prompts": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                },
                "serverInfo": server_info(),
                "instructions": instructions,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools(&engine.mcp_settings()) })),
        "tools/call" => {
            let (name, args) = tool_call_params(&params);
            let started = Instant::now();
            let result = if name == "suggest_metadata" {
                match prepare_suggestion(engine, &args, session) {
                    Ok(job) => {
                        let name = name.to_string();
                        return Outcome {
                            deferred: Some(Deferred(Box::new(move || {
                                let result = job();
                                log_tool_call(&name, started, &result, 0);
                                tool_response(id, result)
                            }))),
                            ..Default::default()
                        };
                    }
                    Err(e) => Err(e),
                }
            } else {
                let notify = session.notify.as_deref_mut();
                let mut progress = Progress::new(progress_token(Some(&params)), notify);
                // the journal names projects as they were before the call: ids change with a
                // rename or a move, and a deleted project has no title afterwards
                let writes = is_write_tool(name);
                let named = if writes { projects_named(engine, &args) } else { Vec::new() };
                let result = call_tool(engine, name, &args, &mut changes, &mut progress);
                if let (Ok(v), true, false) = (&result, writes, changes.is_empty()) {
                    record_change(engine, name, &args, named, v);
                }
                result
            };
            log_tool_call(name, started, &result, changes.len());
            return tool_call_outcome(id, result, changes);
        }
        "prompts/list" => Ok(json!({ "prompts": prompts() })),
        "prompts/get" => prompt(params.get("name").and_then(|n| n.as_str()).unwrap_or(""), params.get("arguments")).map_err(RpcError::from),
        "resources/list" => list_resources(engine, params.get("cursor")),
        "resources/templates/list" => Ok(json!({ "resourceTemplates": resource_templates() })),
        "resources/read" => read_resource(engine, params.get("uri").and_then(|u| u.as_str()).unwrap_or("")),
        _ => Err(RpcError::from(format!("method not found: {method}"))),
    };
    let response = match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(e) => {
            let mut r = error_response(id, e.code, &e.message);
            if let Some(data) = e.data {
                r["error"]["data"] = data;
            }
            r
        }
    };
    Outcome {
        response: Some(response),
        changes,
        deferred: None,
    }
}

/// The JSON-RPC answer to `tools/call`: a failed tool is a result with `isError`, an
/// unknown tool a protocol error.
fn tool_response(id: Value, result: ToolResult) -> Value {
    let result = match result {
        Ok(v) => {
            // the spec wants an object here; clients reject a bare array
            let v = if v.is_object() { v } else { json!({ "result": v }) };
            json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }],
                "structuredContent": v,
                "isError": false,
            })
        }
        Err(ToolError::Unknown(n)) => return error_response(id, -32602, &format!("unknown tool: {n}")),
        Err(ToolError::Failed(msg)) => json!({ "content": [{ "type": "text", "text": msg }], "isError": true }),
    };
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// A protocol-level failure (as opposed to a tool that ran and failed).
struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn invalid_params(message: impl Into<String>) -> RpcError {
        RpcError {
            code: -32602,
            message: message.into(),
            data: None,
        }
    }
    /// MCP's own code for a resource that does not exist.
    fn resource_not_found(uri: &str) -> RpcError {
        RpcError {
            code: -32002,
            message: format!("resource not found: {uri}"),
            data: Some(json!({ "uri": uri })),
        }
    }
}

impl From<String> for RpcError {
    fn from(message: String) -> Self {
        RpcError {
            code: -32601,
            message,
            data: None,
        }
    }
}

fn tool_call_params(params: &Value) -> (&str, Value) {
    (
        params.get("name").and_then(|n| n.as_str()).unwrap_or(""),
        params.get("arguments").cloned().unwrap_or_else(|| json!({})),
    )
}

fn tool_call_outcome(id: Value, result: ToolResult, changes: Vec<Change>) -> Outcome {
    Outcome {
        response: Some(tool_response(id, result)),
        changes,
        deferred: None,
    }
}

/// One line per tool call in the app log: writes at info (the spec wants every write to the
/// library logged), reads at debug, failures at warn. Arguments stay out; a path or a name
/// an agent passed is not something a user should find in a log they send in.
fn log_tool_call(name: &str, started: Instant, result: &ToolResult, changes: usize) {
    let ms = started.elapsed().as_millis();
    match result {
        Ok(_) if is_write_tool(name) => tracing::info!("mcp: {name} ok in {ms} ms, {changes} change(s)"),
        Ok(_) => tracing::debug!("mcp: {name} ok in {ms} ms"),
        Err(ToolError::Unknown(n)) => tracing::warn!("mcp: unknown tool {n}"),
        Err(ToolError::Failed(msg)) => tracing::warn!("mcp: {name} failed in {ms} ms: {msg}"),
    }
}

/// Tools that put something into the trash; they need "allow deleting" on top of writes.
fn is_delete_tool(name: &str) -> bool {
    matches!(
        name,
        "delete_file" | "delete_project" | "resolve_duplicates" | "remove_shared_files"
    )
}

fn is_write_tool(name: &str) -> bool {
    is_delete_tool(name)
        || matches!(
            name,
            "update_metadata"
                | "set_page_thumbnail"
                | "batch_update"
                | "execute_import"
                | "promote_inbox"
                | "rename_project"
                | "move_projects"
                | "set_favorite"
                | "add_to_collection"
                | "move_files"
                | "remove_empty_folders"
                | "organize"
                | "pack_projects"
                | "unpack_projects"
        )
}

/// What the shell calls: the same as [`handle_with`] over a shared engine, except that
/// `execute_import` holds the lock only to plan and to finish. Unpacking and copying, the
/// slow part of a big import, runs while the window's commands can still get at the engine.
/// An answer that comes back `deferred` is finished by the caller, after this returned and
/// with it the lock.
pub fn handle_shared(engine: &SharedEngine, message: &Value, session: &mut Session) -> Outcome {
    let import_call = message
        .get("method")
        .and_then(|m| m.as_str())
        .filter(|m| *m == "tools/call")
        .and_then(|_| message.get("id").cloned().filter(|v| !v.is_null()))
        .filter(|_| message.get("params").and_then(|p| p.get("name")).and_then(|n| n.as_str()) == Some("execute_import"));
    let Some(id) = import_call else {
        let mut engine = engine.lock().unwrap_or_else(|e| e.into_inner());
        return handle_with(&mut engine, message, session);
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let (name, args) = tool_call_params(&params);
    let started = Instant::now();
    let mut changes = Vec::new();
    // the client that asked hears about it (#102), and so does the window
    let mut progress = Progress::new(progress_token(Some(&params)), session.notify.as_deref_mut());
    let window = &mut session.import_progress;
    let mut to_window = |p: ImportProgress| {
        if let Some(show) = window.as_mut() {
            show(p)
        }
    };
    let result = execute_import_shared(engine, &args, &mut changes, &mut progress, &mut to_window);
    if let (Ok(v), false) = (&result, changes.is_empty()) {
        let engine = engine.lock().unwrap_or_else(|e| e.into_inner());
        record_change(&engine, name, &args, Vec::new(), v);
    }
    log_tool_call(name, started, &result, changes.len());
    tool_call_outcome(id, result, changes)
}

fn execute_import_shared(
    engine: &SharedEngine,
    args: &Value,
    changes: &mut Vec<Change>,
    progress: &mut Progress,
    to_window: &mut dyn FnMut(ImportProgress),
) -> ToolResult {
    let (req, plan) = {
        let engine = engine.lock().unwrap_or_else(|e| e.into_inner());
        write_gate(&engine, "execute_import")?;
        let req = import_request(&engine, args)?;
        let plan = engine.plan_import(&req)?;
        (req, plan)
    };
    let mut step = |p: ImportProgress| {
        progress.importing(&req, &p);
        to_window(p);
    };
    // no lock held: the window keeps answering while files move
    let report = plan.run(&req, &mut step)?;
    let report = {
        let mut engine = engine.lock().unwrap_or_else(|e| e.into_inner());
        engine.finish_import(&req, report, &mut step)?
    };
    changes.push(Change::Library {
        root_id: Some(req.root_id.clone()),
        reason: "import".into(),
    });
    Ok(serde_json::to_value(report).unwrap_or_default())
}

fn write_gate(engine: &Engine, name: &str) -> std::result::Result<(), ToolError> {
    let settings = engine.mcp_settings();
    if is_write_tool(name) && !settings.allow_writes {
        return Err(ToolError::Failed(format!(
            "{name} is not available: writes are off. The user can allow them in Settings → MCP server."
        )));
    }
    if is_delete_tool(name) && !settings.allow_deletes {
        return Err(ToolError::Failed(format!(
            "{name} is not available: deleting is off. The user can allow it (to the trash) in Settings → MCP server."
        )));
    }
    Ok(())
}

enum ToolError {
    Unknown(String),
    Failed(String),
}

impl From<EngineError> for ToolError {
    fn from(e: EngineError) -> Self {
        ToolError::Failed(match e {
            EngineError::PageFetchDisabled => "loading model pages is off: the user can turn it on in Settings → Network".into(),
            EngineError::SidecarConflict => "project.yaml changed on disk while this ran; read the project again and retry".into(),
            other => other.to_string(),
        })
    }
}

impl From<String> for ToolError {
    fn from(s: String) -> Self {
        ToolError::Failed(s)
    }
}

type ToolResult = std::result::Result<Value, ToolError>;

// ---- tool catalogue ---------------------------------------------------------------------

fn schema(props: &[(&str, Value)], required: &[&str]) -> Value {
    let mut m = Map::new();
    for (k, v) in props {
        m.insert(k.to_string(), v.clone());
    }
    json!({ "type": "object", "properties": Value::Object(m), "required": required, "additionalProperties": false })
}
fn s(desc: &str) -> Value {
    json!({ "type": "string", "description": desc })
}
fn b(desc: &str) -> Value {
    json!({ "type": "boolean", "description": desc })
}
fn i(desc: &str) -> Value {
    json!({ "type": "integer", "description": desc })
}
fn strings(desc: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "description": desc })
}
fn tool(name: &str, desc: &str, input: Value, read_only: bool, destructive: bool) -> Value {
    json!({
        "name": name,
        "description": desc,
        "inputSchema": input,
        "annotations": { "readOnlyHint": read_only, "destructiveHint": destructive, "idempotentHint": read_only, "openWorldHint": false },
    })
}

/// The tools a client may call right now.
pub fn tools(settings: &McpSettings) -> Vec<Value> {
    let allow_writes = settings.allow_writes;
    let allow_deletes = allow_writes && settings.allow_deletes;
    let mut t = vec![
        tool("list_roots", "The library folders Meshkeep manages, with their ids and last scan.", schema(&[], &[]), true, false),
        tool("library_stats", "Project count, total size and favorites.", schema(&[], &[]), true, false),
        tool(
            "search_projects",
            "Find projects. All filters combine with AND. Use `missing` to find projects that still lack a field; `text` is a full-text search over title, creator, description, tags and file names. Returns summaries; call get_project for details.",
            schema(
                &[
                    ("text", s("Full-text search terms")),
                    ("root_id", s("Only this library root")),
                    ("folder", s("Only projects at or below this folder, relative to the root")),
                    ("tags", strings("Only projects carrying every one of these tags")),
                    ("creator", s("Exact creator name, case-insensitive")),
                    ("license", s("Exact license identifier, e.g. CC-BY-4.0")),
                    ("favorites", b("Only favorites")),
                    ("missing", json!({ "type": "array", "items": { "type": "string", "enum": ["creator", "license", "tags", "description", "source_url"] }, "description": "Only projects lacking every listed field" })),
                    ("sort", json!({ "type": "string", "enum": ["modified", "title", "creator", "size", "added"], "description": "Sort order (default modified)" })),
                    ("limit", i("Page size, 1..200 (default 50)")),
                    ("offset", i("Skip this many results")),
                ],
                &[],
            ),
            true,
            false,
        ),
        tool(
            "get_project",
            "Everything about one project: metadata, files, the folder path, hints read from file names, readmes and shortcuts, and the model page link if one is known.",
            schema(&[("project_id", s("Project id from search_projects"))], &["project_id"]),
            true,
            false,
        ),
        tool(
            "read_project_file",
            "The text of a file inside a project (a readme, a license note, a .url shortcut). Text files up to 256 KiB.",
            schema(&[("project_id", s("Project id")), ("rel_path", s("Path of the file relative to the project folder"))], &["project_id", "rel_path"]),
            true,
            false,
        ),
        tool(
            "fetch_model_page",
            "Read a model page (Printables, Thingiverse, MakerWorld, Thangs) and return the title, creator, license, description and tags it states. Pass a project_id to use the project's own link, or a url. Only works when the user turned on \"Load model pages\" in Settings.",
            schema(&[("project_id", s("Use the project's source link or shortcut")), ("url", s("A model page URL on a supported site"))], &[]),
            true,
            false,
        ),
        tool(
            "creator_suggestions",
            "Creators Meshkeep can propose for projects without one, grouped by creator with the evidence per project.",
            schema(&[], &[]),
            true,
            false,
        ),
        tool("list_inbox", "Loose files in a root's _Inbox folder, waiting to become projects.", schema(&[("root_id", s("Library root id"))], &["root_id"]), true, false),
        tool(
            "list_import_folder",
            "List a folder the user opened for imports (their downloads, by default the first one configured). Non-recursive; archives, model files and folders are what analyze_import takes.",
            schema(&[("path", s("Folder to list; must be one of the configured import folders or inside one. Omit for the first configured folder."))], &[]),
            true,
            false,
        ),
        tool(
            "analyze_import",
            "What importing these paths would create: for each archive, folder or file the proposed name, action, model count and hints (creator, license, link) found in names and readmes. Paths must lie inside the configured import folders.",
            schema(&[("paths", strings("Absolute paths of archives, folders or files"))], &["paths"]),
            true,
            false,
        ),
        tool(
            "find_duplicates",
            "Projects sharing identical model files (by content). Hashes files on first use, so this can take a while on a large library.",
            schema(&[], &[]),
            true,
            false,
        ),
        tool("list_collections", "Manual collections and how many projects each holds.", schema(&[], &[]), true, false),
        tool(
            "get_conventions",
            "The written conventions of a library root (.meshkeep/conventions.yaml): layout pattern, title cleanups, tag format, allowed licenses, duplicate policy and free-text notes. Follow them. Without root_id, every root.",
            schema(&[("root_id", s("Library root id"))], &[]),
            true,
            false,
        ),
        tool(
            "check_conventions",
            "Where projects of a root deviate from its conventions: wrong folder, a title the rules would clean, a license outside the list, tags not in the format. `fixable` says whether organize can fix it.",
            schema(&[("root_id", s("Library root id"))], &["root_id"]),
            true,
            false,
        ),
        tool(
            "scan_root",
            "Rescan a library root so the index reflects the disk (after files changed outside the app).",
            schema(&[("root_id", s("Library root id"))], &["root_id"]),
            true,
            false,
        ),
    ];
    if settings.allow_ai {
        let mut ai = tool(
            "suggest_metadata",
            "Ask Meshkeep's own AI assistant what a project is: it looks at the project's preview picture, its file names, readme and license text, the metadata already there and the tags the library uses, and proposes title, creator, license, description and tags. For an agent that cannot see the preview itself. Uses the AI provider and key the user set up in Settings (one request per project; an answer is cached until the project changes) and sends those inputs there, never model geometry. Nothing is written: check the proposal and write what holds with update_metadata.",
            schema(&[("project_id", s("Project id"))], &["project_id"]),
            true,
            false,
        );
        ai["annotations"]["openWorldHint"] = json!(true);
        t.push(ai);
    }
    if allow_writes {
        t.extend([
            tool(
                "update_metadata",
                "Write metadata into a project's project.yaml. Only the fields you pass change; an empty string clears a field. `tags` replaces the tag list, `add_tags`/`remove_tags` adjust it. Tags are lowercase words.",
                schema(
                    &[
                        ("project_id", s("Project id")),
                        ("title", s("Display title")),
                        ("creator", s("Designer or brand")),
                        ("license", s("License identifier, e.g. CC-BY-NC-SA-4.0, CC0-1.0, MIT, Personal use")),
                        ("source_url", s("The model's web page")),
                        ("description", s("A short description")),
                        ("tags", strings("Replace all tags")),
                        ("add_tags", strings("Tags to add")),
                        ("remove_tags", strings("Tags to remove")),
                        ("recommended_material", s("e.g. PLA, PETG")),
                        ("supports_required", b("Whether printing needs supports")),
                        ("notes", s("Printing notes")),
                    ],
                    &["project_id"],
                ),
                false,
                false,
            ),
            tool(
                "set_page_thumbnail",
                "Download the cover picture of the project's model page and make it the project's preview. The picture is saved inside the project folder (.meshkeep/cover.jpg, .png or .webp) and project.yaml points at it. Needs a link to a supported model site in the project and \"Load model pages\" turned on in Settings.",
                schema(&[("project_id", s("Project id"))], &["project_id"]),
                false,
                false,
            ),
            tool(
                "batch_update",
                "The same change on many projects: add or remove tags, set creator or license (empty string clears).",
                schema(
                    &[
                        ("project_ids", strings("Project ids")),
                        ("add_tags", strings("Tags to add")),
                        ("remove_tags", strings("Tags to remove")),
                        ("creator", s("Set the creator")),
                        ("license", s("Set the license")),
                    ],
                    &["project_ids"],
                ),
                false,
                false,
            ),
            tool(
                "execute_import",
                "Create projects from archives, folders or files in the import folders (see analyze_import for the items). Each item: source path, action (project | packed | inbox | skip) and the project name. With `packed` (zip only) the archive itself goes into the new project folder unextracted and the app reads the models from it; with archive_policy trash or originals it is moved there, otherwise copied. With `project` a zip or 7z is extracted into the new project folder; a folder is copied; a loose model file (stl, 3mf, obj, ...) is copied into the new folder as it is, never extracted. A failed item leaves nothing behind. With apply_hints the creator, license and link found in the files are written into each new project.yaml; with fetch_pages the model page is read too (needs the network setting). archive_policy applies to zip and 7z only, never to model files: keep (copy the archive into the project), originals (move it to <root>/_Originals), trash, or leave (leave it where it is).",
                schema(
                    &[
                        ("root_id", s("Library root that receives the projects")),
                        ("items", json!({ "type": "array", "items": { "type": "object", "properties": { "source": { "type": "string" }, "action": { "type": "string", "enum": ["project", "packed", "inbox", "skip"] }, "name": { "type": "string" } }, "required": ["source", "action"] }, "description": "What to import" })),
                        ("archive_policy", json!({ "type": "string", "enum": ["keep", "originals", "trash", "leave"], "description": "What happens to archives after extraction (default leave)" })),
                        ("apply_hints", b("Write detected creator, license and link into the new projects (default true)")),
                        ("fetch_pages", b("Also read each new project's model page (default false)")),
                    ],
                    &["root_id", "items"],
                ),
                false,
                false,
            ),
            tool(
                "promote_inbox",
                "Turn inbox files into projects, each with its own name.",
                schema(
                    &[
                        ("root_id", s("Library root id")),
                        ("items", json!({ "type": "array", "items": { "type": "object", "properties": { "file": { "type": "string" }, "name": { "type": "string" } }, "required": ["file", "name"] }, "description": "Inbox file name and the project name it becomes" })),
                    ],
                    &["root_id", "items"],
                ),
                false,
                false,
            ),
            tool(
                "rename_project",
                "Rename a project's folder. Metadata, favorites and collections follow it; the id changes.",
                schema(&[("project_id", s("Project id")), ("new_name", s("New folder name"))], &["project_id", "new_name"]),
                false,
                false,
            ),
            tool(
                "move_projects",
                "Move projects into another folder of a library (created when missing). Ids change.",
                schema(
                    &[("project_ids", strings("Project ids")), ("dest_root", s("Target library root id")), ("dest_rel", s("Target folder relative to the root, empty for the root itself"))],
                    &["project_ids", "dest_root"],
                ),
                false,
                false,
            ),
            tool(
                "set_favorite",
                "Mark or unmark a project as favorite.",
                schema(&[("project_id", s("Project id")), ("favorite", b("true to mark"))], &["project_id", "favorite"]),
                false,
                false,
            ),
            tool(
                "add_to_collection",
                "Add projects to a manual collection, by id or by name (a new collection is created for an unknown name).",
                schema(
                    &[("project_ids", strings("Project ids")), ("collection_id", s("Existing collection id")), ("name", s("Collection name, used when no id is given"))],
                    &["project_ids"],
                ),
                false,
                false,
            ),
            tool(
                "pack_projects",
                "Pack projects (LIB-9): the loose model files of each project go into <folder>.zip inside its folder (deflate, verified against the files on disk), project.yaml names the archive, and the loose models move to the trash. Images and readmes stay loose. The app keeps reading models, previews and duplicates from the archive. Saves space and, on synced folders, a lot of files. With dry_run only lists what would be packed.",
                schema(&[("project_ids", strings("Project ids")), ("dry_run", b("Only report"))], &["project_ids"]),
                false,
                false,
            ),
            tool(
                "unpack_projects",
                "Extract packed projects back into their folders (nothing is overwritten; a download's single wrapper folder is stripped). With keep_archive the zip stays as an attachment, otherwise it goes to the trash. With dry_run only lists the files that would appear.",
                schema(
                    &[("project_ids", strings("Project ids")), ("keep_archive", b("Keep the zip in the project (default false)")), ("dry_run", b("Only report"))],
                    &["project_ids"],
                ),
                false,
                false,
            ),
            tool(
                "organize",
                "Fix the fixable deviations from a root's conventions: clean titles and tags through project.yaml, move projects into the folder the layout names. Licenses are only reported. With dry_run returns the plan.",
                schema(&[("root_id", s("Library root id")), ("dry_run", b("Only return the plan"))], &["root_id"]),
                false,
                false,
            ),
            tool(
                "move_files",
                "Move files out of a project into a folder of a root: an existing project, or a new folder that becomes a project once a model is in it (e.g. to take a loose model out of a creator's collection). The destination must not lie inside another project. A source left without models and project.yaml is dropped. With dry_run nothing moves.",
                schema(
                    &[
                        ("project_id", s("Project the files are in")),
                        ("rel_paths", strings("Files relative to that project")),
                        ("dest_root", s("Target root id (default: the project's root)")),
                        ("dest_rel", s("Target folder relative to the root, e.g. Cinderwing3D/Baby Rose")),
                        ("dry_run", b("Only report what would move")),
                    ],
                    &["project_id", "rel_paths", "dest_rel"],
                ),
                false,
                false,
            ),
            tool(
                "remove_empty_folders",
                "Remove folders that hold nothing at all (after moves), deepest first; a folder with any file left stays, so do the root, the inbox and the app's folders. With dry_run only lists them.",
                schema(
                    &[("root_id", s("Library root id")), ("rel", s("Only below this folder (default: the whole root)")), ("dry_run", b("Only list the folders"))],
                    &["root_id"],
                ),
                false,
                false,
            ),
        ]);
    }
    if allow_deletes {
        t.extend([
            tool(
                "delete_file",
                "Move one file of a project to the trash (never project.yaml). A project left without models and project.yaml is dropped from the library. With dry_run nothing is deleted.",
                schema(&[("project_id", s("Project id")), ("rel_path", s("File relative to the project")), ("dry_run", b("Only report"))], &["project_id", "rel_path"]),
                false,
                true,
            ),
            tool(
                "delete_project",
                "Move a whole project folder to the trash (never a library root). With dry_run nothing is deleted.",
                schema(&[("project_id", s("Project id")), ("dry_run", b("Only report"))], &["project_id"]),
                false,
                true,
            ),
            tool(
                "resolve_duplicates",
                "Keep one project of a duplicate group and move the members it fully covers (every model of theirs exists in it, by content) to the trash; what the Duplicates view's \"keep\" does. Run find_duplicates first; `covers` there says what goes. With dry_run only reports.",
                schema(&[("keep_project_id", s("The project to keep")), ("dry_run", b("Only report"))], &["keep_project_id"]),
                false,
                true,
            ),
            tool(
                "remove_shared_files",
                "Thin a project out: move the model files it shares (by content) with other projects to the trash, keeping the other projects; for a creator's collection whose loose models also exist as single, described projects. With dry_run only reports.",
                schema(&[("project_id", s("The project to thin out")), ("dry_run", b("Only report"))], &["project_id"]),
                false,
                true,
            ),
        ]);
    }
    t
}

fn prompts() -> Vec<Value> {
    vec![json!({
        "name": "enrich_library",
        "description": "Fill in missing creator, license, tags and descriptions across the library, with evidence from files and model pages.",
        "arguments": [
            { "name": "scope", "description": "Optional: a root id, folder or search text to limit the work", "required": false },
            { "name": "fields", "description": "Optional: which fields to fill (default: creator, license, tags, source_url)", "required": false }
        ]
    })]
}

fn prompt(name: &str, args: Option<&Value>) -> std::result::Result<Value, String> {
    if name != "enrich_library" {
        return Err(format!("unknown prompt: {name}"));
    }
    let scope = args
        .and_then(|a| a.get("scope"))
        .and_then(|v| v.as_str())
        .unwrap_or("the whole library");
    let fields = args
        .and_then(|a| a.get("fields"))
        .and_then(|v| v.as_str())
        .unwrap_or("creator, license, tags, source_url");
    let text = format!(
        "Enrich the metadata of the 3D-print projects in Meshkeep. Scope: {scope}. Fields: {fields}.\n\n\
Work project by project:\n\
1. search_projects with `missing` for the fields, in pages of 50.\n\
2. For each project, get_project: look at the hints (creator, license, link with confidence and source), the file names and the files. Read a readme with read_project_file when one exists.\n\
3. When a model page link is known (hints or source_url) and fetch_model_page works, read it: its creator, license, tags and description are the best evidence.\n\
4. Write only values you can back with evidence from the files or the page (update_metadata). Keep tags short, lowercase, reuse tags the library already has (search_projects shows them). Leave a field empty rather than guess.\n\
5. Report at the end what you filled, what you left open and why."
    );
    Ok(
        json!({ "description": "Fill missing metadata with evidence", "messages": [{ "role": "user", "content": { "type": "text", "text": text } }] }),
    )
}

// ---- resources (#100) -------------------------------------------------------------------
//
// For clients that browse instead of calling tools: every project is a resource, its text
// files and its preview hang below it. Reading only, so nothing beyond the token applies.
//
//   meshkeep://project/{id}                 the project as JSON (what get_project returns)
//   meshkeep://project/{id}/file/{+path}    a text file of the project (what read_project_file reads)
//   meshkeep://project/{id}/thumbnail       the cached preview picture, PNG
//
// The id is one path segment: `:` and `/` inside it are percent-encoded.

const PROJECT_URI: &str = "meshkeep://project/";
const RESOURCE_PAGE: u32 = 100;

/// Percent-encodes everything outside RFC 3986's unreserved set; `keep_slash` leaves the
/// separators of a relative path alone.
fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn uri_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The resource URI of a project.
pub fn project_uri(id: &str) -> String {
    format!("{PROJECT_URI}{}", uri_encode(id, false))
}

fn file_uri(id: &str, rel: &str) -> String {
    format!("{}/file/{}", project_uri(id), uri_encode(rel, true))
}

fn thumbnail_uri(id: &str) -> String {
    format!("{}/thumbnail", project_uri(id))
}

fn resource_templates() -> Vec<Value> {
    vec![
        json!({
            "uriTemplate": "meshkeep://project/{id}",
            "name": "project",
            "title": "Project",
            "description": "One project as JSON: metadata, files, the folder path, hints and the model page link. The id comes from search_projects or resources/list.",
            "mimeType": "application/json",
        }),
        json!({
            "uriTemplate": "meshkeep://project/{id}/file/{+path}",
            "name": "project-file",
            "title": "Project file",
            "description": "A text file inside a project (readme, license note, .url shortcut), up to 256 KiB. The path is relative to the project folder.",
        }),
        json!({
            "uriTemplate": "meshkeep://project/{id}/thumbnail",
            "name": "project-thumbnail",
            "title": "Project preview",
            "description": "The project's preview picture as the app shows it, when one has been rendered.",
            "mimeType": "image/png",
        }),
    ]
}

/// One page of projects, by title. The cursor is the offset of the next page.
fn list_resources(engine: &Engine, cursor: Option<&Value>) -> std::result::Result<Value, RpcError> {
    let offset = match cursor {
        None | Some(Value::Null) => 0,
        Some(c) => c
            .as_str()
            .and_then(|c| c.parse::<u32>().ok())
            .ok_or_else(|| RpcError::invalid_params("invalid cursor"))?,
    };
    let q = ListQuery {
        sort: SortKey::Title,
        limit: Some(RESOURCE_PAGE),
        offset: Some(offset),
        ..Default::default()
    };
    let items = engine.list_projects(&q).map_err(|e| RpcError {
        code: -32603,
        message: e.to_string(),
        data: None,
    })?;
    let mut out = json!({
        "resources": items.iter().map(|p| {
            let mut about = Vec::new();
            if let Some(c) = p.creator.as_deref().filter(|c| !c.is_empty()) {
                about.push(format!("by {c}"));
            }
            about.push(format!("{} model file{}", p.model_count, if p.model_count == 1 { "" } else { "s" }));
            if !p.tags.is_empty() {
                about.push(p.tags.join(", "));
            }
            json!({
                "uri": project_uri(&p.id),
                "name": if p.rel_path.is_empty() { p.title.as_str() } else { p.rel_path.as_str() },
                "title": p.title,
                "description": about.join(" · "),
                "mimeType": "application/json",
            })
        }).collect::<Vec<_>>(),
    });
    if items.len() as u32 == RESOURCE_PAGE {
        out["nextCursor"] = json!((offset + RESOURCE_PAGE).to_string());
    }
    Ok(out)
}

enum ProjectPart {
    Details,
    File(String),
    Thumbnail,
}

/// Splits a resource URI into the project id and what is asked of it. A client that did
/// not encode the id (`meshkeep://project/<root>:<folder>/<sub>`) is understood too, as long
/// as that names a project.
fn parse_project_uri(engine: &Engine, uri: &str) -> Option<(Project, ProjectPart)> {
    let rest = uri.strip_prefix(PROJECT_URI)?;
    let (id, tail) = match rest.split_once('/') {
        Some((id, tail)) => (id, Some(tail)),
        None => (rest, None),
    };
    let part = match tail {
        None | Some("") => Some(ProjectPart::Details),
        Some("thumbnail") => Some(ProjectPart::Thumbnail),
        Some(t) => t
            .strip_prefix("file/")
            .and_then(uri_decode)
            .filter(|rel| !rel.is_empty())
            .map(ProjectPart::File),
    };
    if let (Some(part), Some(p)) = (part, uri_decode(id).and_then(|id| engine.get_project(&id).ok())) {
        return Some((p, part));
    }
    let p = engine.get_project(&uri_decode(rest)?).ok()?;
    Some((p, ProjectPart::Details))
}

/// Files worth offering to a browsing client as text: small, and named like text.
fn looks_textual(rel: &str, size: u64) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    let textual = match name.rsplit_once('.') {
        Some((_, ext)) => matches!(
            ext,
            "txt" | "md" | "markdown" | "url" | "readme" | "json" | "yaml" | "yml" | "html" | "htm" | "csv" | "ini" | "cfg"
        ),
        None => matches!(name.as_str(), "readme" | "license" | "licence" | "copying" | "notes"),
    };
    textual && size <= MAX_TEXT_BYTES
}

fn text_mime(rel: &str) -> &'static str {
    match rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
        "md" | "markdown" => "text/markdown",
        "json" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "html" | "htm" => "text/html",
        _ => "text/plain",
    }
}

fn read_resource(engine: &Engine, uri: &str) -> std::result::Result<Value, RpcError> {
    use base64::Engine as _;
    let (p, part) = parse_project_uri(engine, uri).ok_or_else(|| RpcError::resource_not_found(uri))?;
    let content = match part {
        ProjectPart::Details => {
            let mut v = project_details(engine, &p);
            // where a browsing client goes next
            v["thumbnail_uri"] = json!(p.thumb.as_ref().map(|_| thumbnail_uri(&p.id)));
            if let Some(files) = v["files"].as_array_mut() {
                for (f, entry) in files.iter_mut().zip(&p.files) {
                    if looks_textual(&entry.rel_path, entry.size) {
                        f["uri"] = json!(file_uri(&p.id, &entry.rel_path));
                    }
                }
            }
            json!({ "uri": uri, "mimeType": "application/json", "text": serde_json::to_string_pretty(&v).unwrap_or_default() })
        }
        ProjectPart::File(rel) => {
            if !p.files.iter().any(|f| f.rel_path == rel) {
                return Err(RpcError::resource_not_found(uri));
            }
            let text = project_file_text(engine, &p.id, &rel).map_err(|e| match e {
                ToolError::Failed(m) | ToolError::Unknown(m) => RpcError::invalid_params(m),
            })?;
            json!({ "uri": uri, "mimeType": text_mime(&rel), "text": text })
        }
        ProjectPart::Thumbnail => {
            let png = p
                .thumb
                .as_deref()
                .and_then(|key| engine.thumbnail_path(key).ok())
                .and_then(|path| std::fs::read(path).ok())
                .ok_or_else(|| RpcError::resource_not_found(uri))?;
            json!({ "uri": uri, "mimeType": "image/png", "blob": base64::engine::general_purpose::STANDARD.encode(png) })
        }
    };
    Ok(json!({ "contents": [content] }))
}

// ---- argument helpers -------------------------------------------------------------------

fn arg_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}
fn need_str(args: &Value, key: &str) -> std::result::Result<String, ToolError> {
    arg_str(args, key)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ToolError::Failed(format!("missing argument: {key}")))
}
fn arg_strings(args: &Value, key: &str) -> Option<Vec<String>> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
}
fn arg_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

/// The `execute_import` arguments as an [`ImportRequest`], every source checked against the
/// allowed import folders.
fn import_request(engine: &Engine, args: &Value) -> std::result::Result<ImportRequest, ToolError> {
    let dirs = engine.mcp_settings().import_dirs;
    let root_id = need_str(args, "root_id")?;
    let mut items = Vec::new();
    for it in args.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
        let source = allowed_path(&dirs, Path::new(&need_str(&it, "source")?))?;
        let action = match arg_str(&it, "action").as_deref() {
            Some("project") => ImportAction::Project,
            Some("packed") => ImportAction::Packed,
            Some("inbox") => ImportAction::Inbox,
            Some("skip") => ImportAction::Skip,
            other => return Err(format!("unknown action {other:?}; use project, packed, inbox or skip").into()),
        };
        let name = arg_str(&it, "name").unwrap_or_else(|| source.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        items.push(ImportRequestItem { source, action, name });
    }
    if items.is_empty() {
        return Err("pass at least one item".to_string().into());
    }
    let archive_policy = match arg_str(args, "archive_policy").as_deref() {
        Some("keep") => ArchivePolicy::Keep,
        Some("originals") => ArchivePolicy::Originals,
        Some("trash") => ArchivePolicy::Trash,
        None | Some("leave") => ArchivePolicy::Leave,
        Some(other) => return Err(format!("unknown archive_policy {other}").into()),
    };
    let req = ImportRequest {
        root_id: root_id.clone(),
        items,
        archive_policy,
        apply_hints: arg_bool(args, "apply_hints").unwrap_or(true),
        fetch_pages: arg_bool(args, "fetch_pages").unwrap_or(false),
    };
    Ok(req)
}

// ---- the in-app AI suggestion (#101) --------------------------------------------------------

type SuggestionJob = Box<dyn FnOnce() -> ToolResult + Send>;

/// Everything `suggest_metadata` needs from the engine, gathered under its lock; the
/// returned job makes the provider call and needs the engine no more. The rules of ADR-0003
/// hold on this path as in the window: no key, no request; only the documented inputs
/// leave; the answer is validated and never written.
fn prepare_suggestion(engine: &Engine, args: &Value, session: &Session) -> std::result::Result<SuggestionJob, ToolError> {
    if !engine.mcp_settings().allow_ai {
        return Err(ToolError::Failed(
            "suggest_metadata is not available: AI suggestions for agents are off. The user can allow them in Settings → MCP server."
                .into(),
        ));
    }
    let id = need_str(args, "project_id")?;
    let key = match session.ai_key {
        // the key of the configured service, and of no other
        Some(read) => read(engine.ai_settings().provider).map_err(|e| ToolError::Failed(format!("the AI key could not be read: {e}")))?,
        None => None,
    };
    let provider = engine.ai_provider(key.as_deref()).map_err(|e| match e {
        EngineError::AiDisabled => {
            ToolError::Failed("AI assistance is not set up: the user can store an API key in Settings → AI assistance.".into())
        }
        other => other.into(),
    })?;
    let prepared = engine.ai_prepare_suggestion(&id)?;
    Ok(Box::new(move || {
        let suggestion = crate::ai::run_suggestion(prepared, provider.as_ref())?;
        let mut v = serde_json::to_value(&suggestion).map_err(|e| e.to_string())?;
        v["project_id"] = json!(id);
        v["note"] =
            json!("A proposal, nothing was written. Keep what the files or a model page back up and write it with update_metadata.");
        Ok(v)
    }))
}

// ---- tools --------------------------------------------------------------------------------

// ---- the journal of what agents changed (#103) ----------------------------------------------

fn last_segment(rel: &str) -> &str {
    rel.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(rel)
}

/// The projects a call names in its arguments, with the titles they have right now.
fn projects_named(engine: &Engine, args: &Value) -> Vec<AuditProject> {
    let mut ids: Vec<String> = ["project_id", "keep_project_id"].iter().filter_map(|k| arg_str(args, k)).collect();
    ids.extend(arg_strings(args, "project_ids").unwrap_or_default());
    ids.into_iter()
        .filter_map(|id| engine.get_project(&id).ok())
        .map(|p| AuditProject { id: p.id, title: p.title })
        .collect()
}

/// The projects a result names on top: the ones a tool created, moved to or took away.
fn projects_in_result(args: &Value, v: &Value) -> Vec<AuditProject> {
    let mut out = Vec::new();
    let mut push = |id: Option<&str>, title: Option<&str>| {
        if let (Some(id), Some(title)) = (id, title) {
            out.push(AuditProject {
                id: id.to_string(),
                title: title.to_string(),
            });
        }
    };
    // a tool that answers with the project itself
    push(v.get("id").and_then(|i| i.as_str()), v.get("title").and_then(|t| t.as_str()));
    // an import lists the folders it created, relative to the root
    if let (Some(root), Some(rels)) = (
        args.get("root_id").and_then(|r| r.as_str()),
        v.get("projects").and_then(|p| p.as_array()),
    ) {
        for rel in rels.iter().filter_map(|r| r.as_str()) {
            push(Some(&Project::make_id(root, rel)), Some(last_segment(rel)));
        }
    }
    for key in ["created", "moved", "trashed", "applied", "projects"] {
        for row in v.get(key).and_then(|r| r.as_array()).into_iter().flatten() {
            let id = row.get("id").or_else(|| row.get("project_id")).and_then(|i| i.as_str());
            let title = row
                .get("title")
                .and_then(|t| t.as_str())
                .or_else(|| row.get("rel_path").and_then(|r| r.as_str()).map(last_segment));
            push(id, title);
        }
    }
    if let Some(dest) = v.get("dest").filter(|d| d.is_object()) {
        push(
            dest.get("id").and_then(|i| i.as_str()),
            dest.get("rel_path").and_then(|r| r.as_str()).map(last_segment),
        );
    }
    out
}

/// Writes one line into the journal. A journal that cannot be written does not undo or fail
/// the change it would have recorded; it is logged.
fn record_change(engine: &Engine, tool: &str, args: &Value, mut projects: Vec<AuditProject>, result: &Value) {
    if matches!(tool, "rename_project" | "move_projects") {
        // these give projects a new id: the result names them as they can be found now
        projects.clear();
    }
    projects.extend(projects_in_result(args, result));
    let failed = ["failed", "errors"]
        .iter()
        .filter_map(|k| result.get(k).and_then(|f| f.as_array()))
        .map(|a| a.len() as u32)
        .sum();
    let entry = AuditEntry::new(tool, args, projects, failed);
    if let Err(e) = crate::audit::append(engine.data_dir(), &entry) {
        tracing::warn!("MCP journal: {e}");
    }
}

fn call_tool(engine: &mut Engine, name: &str, args: &Value, changes: &mut Vec<Change>, progress: &mut Progress) -> ToolResult {
    write_gate(engine, name)?;
    let dry_run = arg_bool(args, "dry_run").unwrap_or(false);
    match name {
        "list_roots" => {
            let roots = engine.roots()?;
            Ok(json!({ "roots": roots
                .iter()
                .map(|r| json!({
                    "id": r.id, "path": r.path, "mode": r.mode, "status": r.status,
                    "last_scan_at": r.last_scan_at.map(|t| t.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()),
                    "projects": r.last_scan.as_ref().map(|s| s.projects),
                }))
                .collect::<Vec<_>>() }))
        }
        "library_stats" => {
            let (projects, bytes) = engine.count(None)?;
            Ok(json!({ "projects": projects, "total_bytes": bytes, "favorites": engine.favorite_count()? }))
        }
        "search_projects" => {
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|l| l.clamp(1, MAX_LIST as u64))
                .unwrap_or(50) as u32;
            let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let missing = arg_strings(args, "missing")
                .unwrap_or_default()
                .iter()
                .filter_map(|m| serde_json::from_value::<MissingField>(Value::String(m.clone())).ok())
                .collect();
            let sort = arg_str(args, "sort")
                .and_then(|v| serde_json::from_value::<SortKey>(Value::String(v)).ok())
                .unwrap_or_default();
            let q = ListQuery {
                root_id: arg_str(args, "root_id"),
                path_prefix: arg_str(args, "folder"),
                tags: arg_strings(args, "tags").unwrap_or_default(),
                text: arg_str(args, "text"),
                favorites: arg_bool(args, "favorites").unwrap_or(false),
                collection_id: None,
                creator: arg_str(args, "creator"),
                license: arg_str(args, "license"),
                material: None,
                file_type: None,
                missing,
                sort,
                limit: Some(limit),
                offset: Some(offset),
            };
            let items = engine.list_projects(&q)?;
            let more = items.len() as u32 == limit;
            Ok(json!({
                "projects": items.iter().map(|p| json!({
                    "id": p.id, "title": p.title, "root_id": p.root_id, "rel_path": p.rel_path, "creator": p.creator, "tags": p.tags,
                    "model_count": p.model_count, "file_count": p.file_count, "total_bytes": p.total_bytes, "has_sidecar": p.has_sidecar,
                    "favorite": p.favorite, "offline": p.offline, "packed": p.packed.is_some(),
                })).collect::<Vec<_>>(),
                "next_offset": if more { Some(offset + limit) } else { None },
            }))
        }
        "get_project" => {
            let id = need_str(args, "project_id")?;
            let p = engine.get_project(&id)?;
            Ok(project_details(engine, &p))
        }
        "read_project_file" => {
            let id = need_str(args, "project_id")?;
            let rel = need_str(args, "rel_path")?;
            let text = project_file_text(engine, &id, &rel)?;
            Ok(json!({ "rel_path": rel, "text": text }))
        }
        "fetch_model_page" => {
            let s = match (arg_str(args, "project_id"), arg_str(args, "url")) {
                (Some(id), _) => engine.fetch_model_page(&id)?,
                (None, Some(url)) => engine.fetch_page(&url)?,
                (None, None) => return Err("pass project_id or url".to_string().into()),
            };
            Ok(serde_json::to_value(s).unwrap_or_default())
        }
        "creator_suggestions" => Ok(serde_json::to_value(engine.creator_suggestions()?).unwrap_or_default()),
        "list_inbox" => {
            let root = need_str(args, "root_id")?;
            Ok(json!({ "files": engine.list_inbox(&root)? }))
        }
        "list_import_folder" => {
            let dirs = engine.mcp_settings().import_dirs;
            let dir = match arg_str(args, "path") {
                Some(p) => allowed_path(&dirs, Path::new(&p))?,
                None => dirs.first().cloned().ok_or_else(|| ToolError::Failed(NO_IMPORT_DIRS.into()))?,
            };
            Ok(json!({ "path": dir, "entries": list_folder(&dir)? }))
        }
        "analyze_import" => {
            let dirs = engine.mcp_settings().import_dirs;
            let paths = arg_strings(args, "paths").unwrap_or_default();
            if paths.is_empty() {
                return Err("pass at least one path".to_string().into());
            }
            let mut checked = Vec::new();
            for p in &paths {
                checked.push(allowed_path(&dirs, Path::new(p))?);
            }
            Ok(json!({ "items": engine.analyze_import(&checked) }))
        }
        "find_duplicates" => {
            let r = engine.find_duplicates(|p| progress.hashing(p))?;
            Ok(json!({
                "candidates": r.candidates, "hashed": r.hashed,
                "groups": r.groups.iter().map(|g| json!({
                    "kind": g.kind, "files": g.files, "bytes": g.bytes,
                    "members": g.members.iter().map(|m| json!({ "id": m.project.id, "title": m.project.title, "rel_path": m.project.rel_path, "shared_files": m.shared_files, "model_files": m.model_files, "covers": m.covers, "shared": m.shared })).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            }))
        }
        "list_collections" => Ok(json!({ "collections": engine
            .collections()
            .iter()
            .map(|c| json!({ "id": c.id, "name": c.name, "projects": c.projects.len() }))
            .collect::<Vec<_>>() })),
        "get_conventions" => {
            let roots: Vec<_> = match arg_str(args, "root_id") {
                Some(id) => vec![engine.root(&id)?],
                None => engine.roots()?,
            };
            Ok(json!({ "roots": roots.iter().map(|r| {
                let (conventions, error) = match engine.conventions(&r.id) {
                    Ok(c) => (c, None),
                    Err(e) => (None, Some(e.to_string())),
                };
                json!({ "root_id": r.id, "path": r.path, "file": r.path.join(crate::conventions::CONVENTIONS_REL), "conventions": conventions, "error": error })
            }).collect::<Vec<_>>() }))
        }
        "check_conventions" => {
            let root = need_str(args, "root_id")?;
            Ok(serde_json::to_value(engine.check_conventions(&root)?).unwrap_or_default())
        }
        "pack_projects" | "unpack_projects" => {
            let ids = arg_strings(args, "project_ids").unwrap_or_default();
            if ids.is_empty() {
                return Err("pass at least one project id".to_string().into());
            }
            let packing = name == "pack_projects";
            if dry_run {
                let mut rows = Vec::new();
                for id in &ids {
                    let p = engine.get_project(id)?;
                    rows.push(if packing {
                        let models: Vec<&crate::model::FileEntry> = p.files.iter().filter(|f| f.kind == FileKind::Model).collect();
                        json!({
                            "id": id, "already_packed": p.packed.is_some(),
                            "would_pack": models.iter().map(|f| f.rel_path.as_str()).collect::<Vec<_>>(),
                            "bytes": models.iter().map(|f| f.size).sum::<u64>(),
                        })
                    } else {
                        let prefix = p.packed.as_deref().map(|a| format!("{a}/"));
                        json!({
                            "id": id, "packed": p.packed,
                            "entries": p.files.iter().filter(|f| prefix.as_deref().is_some_and(|x| f.rel_path.starts_with(x))).map(|f| f.rel_path.as_str()).collect::<Vec<_>>(),
                            "bytes": p.files.iter().filter(|f| prefix.as_deref().is_some_and(|x| f.rel_path.starts_with(x))).map(|f| f.size).sum::<u64>(),
                        })
                    });
                }
                return Ok(json!({ "dry_run": true, "projects": rows }));
            }
            // progress in projects: the files of the one in work are its fraction
            let total = ids.len() as f64;
            let mut on_step = |p: crate::engine::PackProgress| {
                let at = ids.iter().position(|id| *id == p.project_id).unwrap_or(0);
                let files = if p.total == 0 {
                    0.0
                } else {
                    f64::from(p.index) / f64::from(p.total)
                };
                let (share, verb) = match p.phase.as_str() {
                    "pack" => (files * 0.8, "Packing"),
                    "verify" => (0.8, "Verifying"),
                    _ => (files, "Unpacking"),
                };
                progress.report(at as f64 + share.min(0.99), Some(total), || {
                    format!("{verb} project {} of {}: {}", at + 1, ids.len(), p.name)
                });
            };
            let r = if packing {
                engine.pack_projects(&ids, &mut on_step)
            } else {
                engine.unpack_projects(&ids, arg_bool(args, "keep_archive").unwrap_or(false), &mut on_step)
            };
            if !r.projects.is_empty() {
                changes.push(Change::Library {
                    root_id: None,
                    reason: "pack".into(),
                });
            }
            Ok(json!({
                "projects": r.projects.iter().map(|p| json!({ "id": p.id, "rel_path": p.rel_path, "packed": p.packed, "model_count": p.model_count, "total_bytes": p.total_bytes })).collect::<Vec<_>>(),
                "failed": r.failed, "bytes_before": r.bytes_before, "bytes_after": r.bytes_after, "warnings": r.warnings,
            }))
        }
        "organize" => {
            let root = need_str(args, "root_id")?;
            let r = engine.organize(&root, dry_run)?;
            if !dry_run && !r.applied.is_empty() {
                changes.push(Change::Library {
                    root_id: Some(root),
                    reason: "move".into(),
                });
            }
            Ok(serde_json::to_value(r).unwrap_or_default())
        }
        "scan_root" => {
            let root = need_str(args, "root_id")?;
            let r = engine.scan_root_as(&root, "mcp", |p| {
                progress.report(f64::from(p.projects_found), None, || {
                    format!("Scanning: {} projects found", p.projects_found)
                })
            })?;
            changes.push(Change::Library {
                root_id: Some(root),
                reason: "scan".into(),
            });
            Ok(serde_json::to_value(r).unwrap_or_default())
        }
        "set_page_thumbnail" => {
            let id = need_str(args, "project_id")?;
            let p = engine.set_page_thumbnail(&id)?;
            changes.push(Change::Project(id));
            Ok(project_view(engine, &p))
        }
        "update_metadata" => {
            let id = need_str(args, "project_id")?;
            let p = engine.get_project(&id)?;
            let tags = match (
                arg_strings(args, "tags"),
                arg_strings(args, "add_tags"),
                arg_strings(args, "remove_tags"),
            ) {
                (Some(t), _, _) => Some(t),
                (None, None, None) => None,
                (None, add, remove) => {
                    let mut t = p.tags.clone();
                    t.extend(add.unwrap_or_default());
                    let remove: Vec<String> = remove.unwrap_or_default().iter().map(|r| r.trim().to_lowercase()).collect();
                    t.retain(|x| !remove.contains(&x.trim().to_lowercase()));
                    Some(t)
                }
            };
            let upd = UpdateMetadata {
                title: arg_str(args, "title"),
                creator: arg_str(args, "creator"),
                license: arg_str(args, "license"),
                source_url: arg_str(args, "source_url"),
                description: arg_str(args, "description"),
                tags,
                recommended_material: arg_str(args, "recommended_material"),
                supports_required: arg_bool(args, "supports_required"),
                notes: arg_str(args, "notes"),
                expected_stamp: p.sidecar_stamp,
                force: false,
            };
            let p = engine.update_metadata(&id, upd)?;
            changes.push(Change::Project(id));
            Ok(project_view(engine, &p))
        }
        "batch_update" => {
            let ids = arg_strings(args, "project_ids").unwrap_or_default();
            let upd = BatchUpdate {
                add_tags: arg_strings(args, "add_tags").unwrap_or_default(),
                remove_tags: arg_strings(args, "remove_tags").unwrap_or_default(),
                creator: arg_str(args, "creator"),
                license: arg_str(args, "license"),
            };
            let r = engine.batch_update_metadata(&ids, &upd)?;
            for id in &ids {
                changes.push(Change::Project(id.clone()));
            }
            Ok(serde_json::to_value(r).unwrap_or_default())
        }
        "execute_import" => {
            let req = import_request(engine, args)?;
            let r = engine.execute_import(&req, |p| progress.importing(&req, &p))?;
            changes.push(Change::Library {
                root_id: Some(req.root_id.clone()),
                reason: "import".into(),
            });
            Ok(serde_json::to_value(r).unwrap_or_default())
        }
        "promote_inbox" => {
            let root_id = need_str(args, "root_id")?;
            let items: Vec<PromoteItem> = args
                .get("items")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|it| {
                    Ok(PromoteItem {
                        file: need_str(it, "file")?,
                        name: need_str(it, "name")?,
                    })
                })
                .collect::<std::result::Result<_, ToolError>>()?;
            let r = engine.promote_inbox_each(&root_id, &items)?;
            changes.push(Change::Library {
                root_id: Some(root_id),
                reason: "promote".into(),
            });
            Ok(json!({
                "created": r.created.iter().map(|p| json!({ "id": p.id, "title": p.title, "rel_path": p.rel_path })).collect::<Vec<_>>(),
                "failed": r.failed,
            }))
        }
        "rename_project" => {
            let id = need_str(args, "project_id")?;
            let p = engine.rename_project(&id, &need_str(args, "new_name")?)?;
            changes.push(Change::Library {
                root_id: Some(p.root_id.clone()),
                reason: "rename".into(),
            });
            Ok(project_view(engine, &p))
        }
        "move_projects" => {
            let ids = arg_strings(args, "project_ids").unwrap_or_default();
            let dest_root = need_str(args, "dest_root")?;
            let r = engine.move_projects(&ids, &dest_root, arg_str(args, "dest_rel").unwrap_or_default().trim())?;
            changes.push(Change::Library {
                root_id: None,
                reason: "move".into(),
            });
            Ok(json!({
                "moved": r.moved.iter().map(|p| json!({ "id": p.id, "title": p.title, "rel_path": p.rel_path, "root_id": p.root_id })).collect::<Vec<_>>(),
                "failed": r.failed,
            }))
        }
        "set_favorite" => {
            let id = need_str(args, "project_id")?;
            let fav = arg_bool(args, "favorite").ok_or_else(|| ToolError::Failed("missing argument: favorite".into()))?;
            let p = engine.set_favorite(&id, fav)?;
            changes.push(Change::Project(id));
            Ok(json!({ "id": p.id, "favorite": p.favorite }))
        }
        "move_files" => {
            let id = need_str(args, "project_id")?;
            let rels = arg_strings(args, "rel_paths").unwrap_or_default();
            if rels.is_empty() {
                return Err("pass at least one file in rel_paths".to_string().into());
            }
            let p = engine.get_project(&id)?;
            let dest = MoveFilesDest {
                root_id: arg_str(args, "dest_root").unwrap_or_else(|| p.root_id.clone()),
                rel: need_str(args, "dest_rel")?,
            };
            if dry_run {
                let missing: Vec<&str> = rels
                    .iter()
                    .filter(|r| !p.files.iter().any(|f| &f.rel_path == *r))
                    .map(|s| s.as_str())
                    .collect();
                if !missing.is_empty() {
                    return Err(format!("not in the project: {}", missing.join(", ")).into());
                }
                return Ok(
                    json!({ "dry_run": true, "would_move": rels, "from": engine.project_dir(&p).ok(), "to": format!("{}/{}", dest.root_id, dest.rel.trim_matches('/')) }),
                );
            }
            let r = engine.move_files(&id, &rels, &dest)?;
            changes.push(Change::Library {
                root_id: Some(dest.root_id.clone()),
                reason: "move".into(),
            });
            if r.source.is_none() {
                changes.push(Change::Library {
                    root_id: Some(p.root_id.clone()),
                    reason: "delete".into(),
                });
            }
            Ok(json!({
                "moved": r.moved, "failed": r.failed,
                "source": r.source.as_ref().map(|p| json!({ "id": p.id, "rel_path": p.rel_path, "model_count": p.model_count })),
                "source_dropped": r.source.is_none(),
                "dest": r.dest.as_ref().map(|p| json!({ "id": p.id, "rel_path": p.rel_path, "model_count": p.model_count, "folder": engine.project_dir(p).ok() })),
            }))
        }
        "remove_empty_folders" => {
            let root = need_str(args, "root_id")?;
            let rel = arg_str(args, "rel");
            let removed = engine.prune_empty_dirs(&root, rel.as_deref(), dry_run)?;
            if !dry_run && !removed.is_empty() {
                changes.push(Change::Library {
                    root_id: Some(root),
                    reason: "scan".into(),
                });
            }
            Ok(json!({ "dry_run": dry_run, "folders": removed }))
        }
        "delete_file" => {
            let id = need_str(args, "project_id")?;
            let rel = need_str(args, "rel_path")?;
            let p = engine.get_project(&id)?;
            let path = engine.resolve_file(&id, &rel)?;
            if dry_run {
                let last_model = p.model_count <= 1 && p.files.iter().any(|f| f.rel_path == rel && f.kind == FileKind::Model);
                return Ok(
                    json!({ "dry_run": true, "would_trash": [path], "project_dropped": last_model && p.sidecar == crate::model::SidecarState::Missing }),
                );
            }
            let after = engine.delete_file(&id, &rel)?;
            changes.push(match &after {
                Some(_) => Change::Project(id.clone()),
                None => Change::Library {
                    root_id: Some(p.root_id.clone()),
                    reason: "delete".into(),
                },
            });
            Ok(
                json!({ "trashed": [path], "project_dropped": after.is_none(), "project": after.map(|p| json!({ "id": p.id, "model_count": p.model_count })) }),
            )
        }
        "delete_project" => {
            let id = need_str(args, "project_id")?;
            let p = engine.get_project(&id)?;
            let dir = engine.project_dir(&p)?;
            if p.rel_path.is_empty() {
                return Err("the library root itself cannot be deleted; remove it in settings"
                    .to_string()
                    .into());
            }
            if dry_run {
                return Ok(json!({ "dry_run": true, "would_trash": [dir], "files": p.files.len() }));
            }
            engine.delete_project(&id)?;
            changes.push(Change::Library {
                root_id: Some(p.root_id.clone()),
                reason: "delete".into(),
            });
            Ok(json!({ "trashed": [dir], "files": p.files.len() }))
        }
        "resolve_duplicates" => {
            let keep = need_str(args, "keep_project_id")?;
            let report = engine.find_duplicates(|p| progress.hashing(p))?;
            let member = report
                .groups
                .iter()
                .flat_map(|g| g.members.iter())
                .find(|m| m.project.id == keep)
                .ok_or_else(|| ToolError::Failed(format!("{keep} is not part of any duplicate group")))?;
            let covered = member.covers.clone();
            if covered.is_empty() {
                return Err(format!("{keep} covers no other project; every other member has a model it lacks").into());
            }
            let mut rows = Vec::new();
            for id in &covered {
                let p = engine.get_project(id)?;
                rows.push(json!({ "id": id, "rel_path": p.rel_path, "folder": engine.project_dir(&p).ok(), "files": p.files.len() }));
            }
            if dry_run {
                return Ok(json!({ "dry_run": true, "keep": keep, "would_trash": rows }));
            }
            let mut trashed = Vec::new();
            let mut failed = Vec::new();
            for (id, row) in covered.iter().zip(rows) {
                match engine.delete_project(id) {
                    Ok(()) => trashed.push(row),
                    Err(e) => failed.push(json!({ "id": id, "message": e.to_string() })),
                }
            }
            changes.push(Change::Library {
                root_id: None,
                reason: "delete".into(),
            });
            Ok(json!({ "keep": keep, "trashed": trashed, "failed": failed }))
        }
        "remove_shared_files" => {
            let id = need_str(args, "project_id")?;
            let report = engine.find_duplicates(|p| progress.hashing(p))?;
            let member = report
                .groups
                .iter()
                .flat_map(|g| g.members.iter())
                .find(|m| m.project.id == id)
                .ok_or_else(|| ToolError::Failed(format!("{id} is not part of any duplicate group")))?;
            let shared = member.shared.clone();
            let p = engine.get_project(&id)?;
            if p.packed.is_some() {
                return Err(format!(
                    "{id} is packed: single files cannot be removed from the archive; unpack it first or use resolve_duplicates"
                )
                .into());
            }
            let dir = engine.project_dir(&p)?;
            let rows: Vec<Value> = shared
                .iter()
                .map(|f| json!({ "rel_path": f.rel_path, "path": dir.join(&f.rel_path), "also_in": f.also_in }))
                .collect();
            let keeps_models = p.model_count as usize > shared.len();
            if dry_run {
                return Ok(
                    json!({ "dry_run": true, "would_trash": rows, "project_dropped": !keeps_models && p.sidecar == crate::model::SidecarState::Missing }),
                );
            }
            let mut trashed = Vec::new();
            let mut failed = Vec::new();
            let mut dropped = false;
            for (f, row) in shared.iter().zip(rows) {
                if dropped {
                    failed.push(json!({ "rel_path": f.rel_path, "message": "the project was dropped before this file" }));
                    continue;
                }
                match engine.delete_file(&id, &f.rel_path) {
                    Ok(after) => {
                        trashed.push(row);
                        dropped = after.is_none();
                    }
                    Err(e) => failed.push(json!({ "rel_path": f.rel_path, "message": e.to_string() })),
                }
            }
            changes.push(if dropped {
                Change::Library {
                    root_id: Some(p.root_id.clone()),
                    reason: "delete".into(),
                }
            } else {
                Change::Project(id.clone())
            });
            Ok(json!({ "trashed": trashed, "failed": failed, "project_dropped": dropped }))
        }
        "add_to_collection" => {
            let ids = arg_strings(args, "project_ids").unwrap_or_default();
            let cid = match (arg_str(args, "collection_id"), arg_str(args, "name")) {
                (Some(id), _) => id,
                (None, Some(name)) => match engine.collections().iter().find(|c| c.name.eq_ignore_ascii_case(name.trim())) {
                    Some(c) => c.id.clone(),
                    None => engine.create_collection(name.trim())?.id,
                },
                (None, None) => return Err("pass collection_id or name".to_string().into()),
            };
            let c = engine.add_to_collection(&cid, &ids)?;
            changes.push(Change::Library {
                root_id: None,
                reason: "collection".into(),
            });
            Ok(json!({ "id": c.id, "name": c.name, "projects": c.projects.len() }))
        }
        other => Err(ToolError::Unknown(other.to_string())),
    }
}

/// The text of a project file, loose or inside a packed archive; refuses big and binary files.
fn project_file_text(engine: &Engine, id: &str, rel: &str) -> std::result::Result<String, ToolError> {
    let located = engine.locate(id, rel)?;
    let size = match &located {
        crate::packed::Located::Disk(path) => std::fs::metadata(path).map_err(|e| e.to_string())?.len(),
        crate::packed::Located::Packed { .. } => engine
            .get_project(id)?
            .files
            .iter()
            .find(|f| f.rel_path == rel)
            .map(|f| f.size)
            .ok_or_else(|| ToolError::Failed(format!("{rel} is not in the packed archive")))?,
    };
    if size > MAX_TEXT_BYTES {
        return Err(format!("{rel} is {size} bytes; only text files up to {MAX_TEXT_BYTES} bytes are read").into());
    }
    let bytes = located.read()?;
    if bytes.iter().take(4096).filter(|b| **b == 0).count() > 0 {
        return Err(format!("{rel} is not a text file").into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

const NO_IMPORT_DIRS: &str = "no import folders are configured; the user can add one in Settings → MCP server";

fn hint_view(h: &crate::hints::Hint) -> Value {
    json!({ "value": h.value, "source": h.source, "confidence": h.confidence })
}

/// `project_view` plus what `get_project` adds: the hints and the model page link.
fn project_details(engine: &Engine, p: &Project) -> Value {
    let mut v = project_view(engine, p);
    if let Ok(h) = engine.project_hints(&p.id) {
        v["hints"] = json!({
            "creator": h.creator.iter().map(hint_view).collect::<Vec<_>>(),
            "license": h.license.iter().map(hint_view).collect::<Vec<_>>(),
            "source_url": h.source_url.iter().map(hint_view).collect::<Vec<_>>(),
        });
    }
    v["model_page_url"] = json!(engine.model_page_url(&p.id).ok().flatten());
    v
}

fn project_view(engine: &Engine, p: &Project) -> Value {
    json!({
        "id": p.id,
        "root_id": p.root_id,
        "rel_path": p.rel_path,
        "folder": engine.project_dir(p).ok(),
        "title": p.title,
        "creator": p.creator,
        "license": p.license,
        "source_url": p.source_url,
        "description": p.description,
        "tags": p.tags,
        "recommended_material": p.material,
        "supports_required": p.supports_required,
        "favorite": p.favorite,
        "sidecar": p.sidecar,
        "offline": p.offline,
        "packed": p.packed,
        "files": p.files.iter().map(|f| json!({ "rel_path": f.rel_path, "kind": f.kind, "size": f.size })).collect::<Vec<_>>(),
    })
}

/// A path the agent may touch: inside one of the configured import folders, after
/// resolving symlinks, so `..` and links cannot lead elsewhere.
fn allowed_path(dirs: &[PathBuf], path: &Path) -> std::result::Result<PathBuf, ToolError> {
    if dirs.is_empty() {
        return Err(NO_IMPORT_DIRS.to_string().into());
    }
    let real = dunce::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    for d in dirs {
        if let Ok(root) = dunce::canonicalize(d) {
            if real.starts_with(&root) {
                return Ok(real);
            }
        }
    }
    Err(format!("{} is outside the import folders the user allowed", path.display()).into())
}

fn list_folder(dir: &Path) -> std::result::Result<Vec<Value>, ToolError> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut out: Vec<(time::OffsetDateTime, Value)> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let modified = meta
            .modified()
            .map(time::OffsetDateTime::from)
            .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
        let kind = if meta.is_dir() {
            "folder"
        } else {
            let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            match ext.as_str() {
                "zip" | "7z" => "archive",
                "rar" => "archive_unsupported",
                _ => match FileKind::from_extension(&ext) {
                    FileKind::Model => "model",
                    FileKind::Image => "image",
                    _ => "file",
                },
            }
        };
        out.push((
            modified,
            json!({
                "path": entry.path(), "name": name, "kind": kind, "size": if meta.is_dir() { Value::Null } else { json!(meta.len()) },
                "modified": modified.format(&time::format_description::well_known::Rfc3339).unwrap_or_default(),
            }),
        ));
    }
    out.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
    Ok(out.into_iter().take(MAX_FOLDER_ENTRIES).map(|(_, v)| v).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SyncMode;

    fn touch(p: &Path, bytes: usize) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![b'x'; bytes]).unwrap();
    }

    fn call(engine: &mut Engine, id: u64, name: &str, args: Value) -> (Value, Vec<Change>) {
        let out = handle(
            engine,
            &json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": args } }),
        );
        (out.response.unwrap(), out.changes)
    }

    fn structured(v: &Value) -> Value {
        assert_eq!(v["result"]["isError"], false, "{v}");
        let s = v["result"]["structuredContent"].clone();
        assert!(s.is_object(), "structuredContent must be an object (clients reject arrays): {s}");
        s
    }

    #[test]
    fn protocol_basics() {
        let data = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(data.path()).unwrap();
        let init = handle(
            &mut engine,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "0" } } }),
        );
        let r = init.response.unwrap();
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(r["result"]["serverInfo"]["name"], "Meshkeep");
        assert!(
            handle(&mut engine, &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
                .response
                .is_none()
        );
        assert_eq!(
            handle(&mut engine, &json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }))
                .response
                .unwrap()["result"],
            json!({})
        );
        let unknown = handle(&mut engine, &json!({ "jsonrpc": "2.0", "id": 3, "method": "nope" }))
            .response
            .unwrap();
        assert_eq!(unknown["error"]["code"], -32601);
        let bad = handle(&mut engine, &json!({ "id": 4 })).response.unwrap();
        assert_eq!(bad["error"]["code"], -32600);
        // a batch answers each request and skips notifications
        let batch = handle(
            &mut engine,
            &json!([{ "jsonrpc": "2.0", "id": 5, "method": "ping" }, { "jsonrpc": "2.0", "method": "notifications/x" }]),
        );
        assert_eq!(batch.response.unwrap().as_array().unwrap().len(), 1);
        // prompts
        let p = handle(&mut engine, &json!({ "jsonrpc": "2.0", "id": 6, "method": "prompts/get", "params": { "name": "enrich_library", "arguments": { "scope": "Dragons" } } })).response.unwrap();
        assert!(p["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("Scope: Dragons"));
        assert_eq!(
            handle(&mut engine, &json!({ "jsonrpc": "2.0", "id": 7, "method": "resources/list" }))
                .response
                .unwrap()["result"]["resources"],
            json!([])
        );
    }

    fn rpc(engine: &mut Engine, method: &str, params: Value) -> Value {
        handle(engine, &json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
            .response
            .unwrap()
    }

    /// #100: projects are resources a client can list, page through and read, with their
    /// text files and preview below them.
    #[test]
    fn projects_are_resources() {
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        touch(&lib.path().join("Maker/Dragon Egg/egg.stl"), 10);
        std::fs::write(lib.path().join("Maker/Dragon Egg/README.md"), "# Dragon Egg\nby Maker").unwrap();
        std::fs::write(lib.path().join("Maker/Dragon Egg/print.pdf"), b"%PDF\0\0").unwrap();
        touch(&lib.path().join("Vase/vase.stl"), 20);
        let mut engine = Engine::open(data.path()).unwrap();
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        let id = format!("{}:Maker/Dragon Egg", root.id);

        let init = rpc(&mut engine, "initialize", json!({}));
        assert_eq!(init["result"]["capabilities"]["resources"]["subscribe"], false);
        assert!(init["result"]["instructions"].as_str().unwrap().contains("meshkeep://project/"));

        let list = rpc(&mut engine, "resources/list", json!({}));
        let resources = list["result"]["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 2);
        assert!(list["result"].get("nextCursor").is_none(), "one page holds them all");
        let egg = &resources[0];
        assert_eq!(egg["title"], "Dragon Egg");
        assert_eq!(egg["name"], "Maker/Dragon Egg");
        assert_eq!(egg["mimeType"], "application/json");
        let uri = egg["uri"].as_str().unwrap();
        assert_eq!(uri, project_uri(&id));
        assert!(
            !uri["meshkeep://project/".len()..].contains(['/', ':', ' ']),
            "the id is one encoded segment: {uri}"
        );
        assert_eq!(
            rpc(&mut engine, "resources/list", json!({ "cursor": "nope" }))["error"]["code"],
            -32602
        );
        assert_eq!(
            rpc(&mut engine, "resources/list", json!({ "cursor": "100" }))["result"]["resources"],
            json!([])
        );

        let templates = rpc(&mut engine, "resources/templates/list", json!({}));
        let templates: Vec<&str> = templates["result"]["resourceTemplates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["uriTemplate"].as_str().unwrap())
            .collect();
        assert_eq!(
            templates,
            [
                "meshkeep://project/{id}",
                "meshkeep://project/{id}/file/{+path}",
                "meshkeep://project/{id}/thumbnail"
            ]
        );

        // the project reads as the JSON get_project returns, plus where to go next
        let read = rpc(&mut engine, "resources/read", json!({ "uri": uri }));
        let content = &read["result"]["contents"][0];
        assert_eq!(content["uri"], uri);
        assert_eq!(content["mimeType"], "application/json");
        let project: Value = serde_json::from_str(content["text"].as_str().unwrap()).unwrap();
        assert_eq!(project["id"], id);
        assert!(project["hints"].is_object());
        assert_eq!(project["thumbnail_uri"], Value::Null, "no preview rendered yet");
        let files = project["files"].as_array().unwrap();
        let readme = files.iter().find(|f| f["rel_path"] == "README.md").unwrap();
        assert!(files.iter().find(|f| f["rel_path"] == "egg.stl").unwrap().get("uri").is_none());
        assert!(files.iter().find(|f| f["rel_path"] == "print.pdf").unwrap().get("uri").is_none());
        // an unencoded id works too
        let raw = rpc(&mut engine, "resources/read", json!({ "uri": format!("meshkeep://project/{id}") }));
        assert_eq!(raw["result"]["contents"][0]["mimeType"], "application/json", "{raw}");

        // a text file
        let text = rpc(&mut engine, "resources/read", json!({ "uri": readme["uri"] }));
        assert_eq!(text["result"]["contents"][0]["mimeType"], "text/markdown");
        assert!(text["result"]["contents"][0]["text"].as_str().unwrap().contains("by Maker"));
        let binary = rpc(&mut engine, "resources/read", json!({ "uri": format!("{uri}/file/print.pdf") }));
        assert_eq!(binary["error"]["code"], -32602);
        assert!(binary["error"]["message"].as_str().unwrap().contains("not a text file"));

        // the preview, once one exists
        let none = rpc(&mut engine, "resources/read", json!({ "uri": format!("{uri}/thumbnail") }));
        assert_eq!(none["error"]["code"], -32002);
        let png_bytes = b"\x89PNG\r\n\x1a\nnot really a picture";
        engine.store_thumbnail(&id, png_bytes).unwrap();
        let read = rpc(&mut engine, "resources/read", json!({ "uri": uri }));
        let project: Value = serde_json::from_str(read["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
        let thumb = project["thumbnail_uri"].as_str().unwrap();
        let png = rpc(&mut engine, "resources/read", json!({ "uri": thumb }));
        assert_eq!(png["result"]["contents"][0]["mimeType"], "image/png");
        use base64::Engine as _;
        assert_eq!(
            png["result"]["contents"][0]["blob"],
            base64::engine::general_purpose::STANDARD.encode(png_bytes)
        );

        // what does not exist says so with MCP's code, and nothing outside a project is reachable
        for missing in [
            "meshkeep://project/nope".to_string(),
            format!("{uri}/file/missing.txt"),
            format!("{uri}/file/..%2F..%2FVase%2Fvase.stl"),
            format!("{uri}/other"),
            "file:///etc/passwd".to_string(),
        ] {
            let r = rpc(&mut engine, "resources/read", json!({ "uri": missing }));
            assert_eq!(r["error"]["code"], -32002, "{missing}: {r}");
            assert_eq!(r["error"]["data"]["uri"], missing);
        }
    }

    /// #101: the app's own AI suggestion as a tool, under the rules of ADR-0003: its own
    /// switch, no request without a key, nothing written.
    #[test]
    fn the_ai_suggestion_is_a_tool_behind_its_own_switch_and_the_key() {
        use crate::ai::{MockMode, MockProvider};
        use std::sync::Arc;
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        touch(&lib.path().join("benchy boat/benchy.stl"), 10);
        std::fs::write(lib.path().join("benchy boat/README.md"), "The jolly 3D printing torture-test").unwrap();
        touch(&lib.path().join("Vase/vase.stl"), 20);
        let mut engine = Engine::open(data.path()).unwrap();
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        let mock = Arc::new(MockProvider::new(MockMode::Ok));
        engine.set_ai_provider(Some(mock.clone()));
        let id = format!("{}:benchy boat", root.id);
        let listed = |e: &mut Engine| {
            rpc(e, "tools/list", json!({}))["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == "suggest_metadata")
                .cloned()
        };
        let ask = |e: &mut Engine, id: &str, key: Option<AiKey>| {
            let out = handle_with(
                e,
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "suggest_metadata", "arguments": { "project_id": id } } }),
                &mut Session {
                    ai_key: key,
                    ..Default::default()
                },
            );
            assert!(out.changes.is_empty(), "a suggestion changes nothing");
            out
        };
        let failure = |out: Outcome| {
            let r = out.finish().response.unwrap();
            assert_eq!(r["result"]["isError"], true, "{r}");
            r["result"]["content"][0]["text"].as_str().unwrap().to_string()
        };
        let stored = |_| Ok(Some("sk-test".to_string()));

        // off by default: not listed, refused even with a key
        assert!(listed(&mut engine).is_none());
        assert!(failure(ask(&mut engine, &id, Some(&stored))).contains("AI suggestions for agents are off"));
        engine
            .set_mcp_settings(McpSettings {
                allow_ai: true,
                ..Default::default()
            })
            .unwrap();
        let tool = listed(&mut engine).unwrap();
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["annotations"]["openWorldHint"], true, "it calls a service outside the machine");

        // no key, no request: whether the shell lends no reader, finds no key or cannot read it
        assert!(failure(ask(&mut engine, &id, None)).contains("API key"));
        assert!(failure(ask(&mut engine, &id, Some(&|_| Ok(None)))).contains("API key"));
        assert!(failure(ask(&mut engine, &id, Some(&|_| Ok(Some("  ".into()))))).contains("API key"));
        assert!(failure(ask(&mut engine, &id, Some(&|_| Err("keyring locked".into())))).contains("keyring locked"));
        assert_eq!(mock.calls(), 0);

        // with a key the call is deferred, so the shell can make it without the engine lock
        let out = ask(&mut engine, &id, Some(&stored));
        assert!(out.response.is_none());
        assert!(out.deferred.is_some());
        assert_eq!(mock.calls(), 0);
        let v = structured(&out.finish().response.unwrap());
        assert_eq!(mock.calls(), 1);
        assert_eq!(v["project_id"], id);
        assert_eq!(v["creator"], "Mock Creator");
        assert_eq!(v["title"], "Benchy Boat");
        assert_eq!(v["cached"], false);
        assert_eq!(v["sent"]["documents"], json!(["README.md"]));
        assert_eq!(v["sent"]["thumbnail"], false);
        assert!(v["note"].as_str().unwrap().contains("nothing was written"));
        // a suggestion is never written
        assert!(!lib.path().join("benchy boat/project.yaml").exists());
        assert_eq!(engine.get_project(&id).unwrap().creator, None);

        // the answer is a cache: asking again costs nothing
        let v = structured(&ask(&mut engine, &id, Some(&stored)).finish().response.unwrap());
        assert_eq!(v["cached"], true);
        assert_eq!(mock.calls(), 1);

        // every provider has its own key: the one asked for is the configured service's
        let asked = std::cell::Cell::new(None);
        let only_openai = |kind| {
            asked.set(Some(kind));
            Ok((kind == crate::ai::AiProviderKind::OpenAi).then(|| "sk-openai".to_string()))
        };
        assert!(failure(ask(&mut engine, &id, Some(&only_openai))).contains("API key"));
        assert_eq!(asked.get(), Some(crate::ai::AiProviderKind::Anthropic));
        engine
            .set_ai_settings(crate::ai::AiSettings {
                provider: crate::ai::AiProviderKind::OpenAi,
                base_url: None,
                model: String::new(),
            })
            .unwrap();
        let v = structured(&ask(&mut engine, &id, Some(&only_openai)).finish().response.unwrap());
        assert_eq!(asked.get(), Some(crate::ai::AiProviderKind::OpenAi));
        assert_eq!(v["cached"], false, "another model, another answer");
        assert_eq!(mock.calls(), 2);
        engine.set_ai_settings(crate::ai::AiSettings::default()).unwrap();

        // inside a batch it runs in place, so the answers keep their order
        let vase = format!("{}:Vase", root.id);
        let batch = handle_with(
            &mut engine,
            &json!([
                { "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "suggest_metadata", "arguments": { "project_id": vase } } },
                { "jsonrpc": "2.0", "id": 2, "method": "ping" },
            ]),
            &mut Session {
                ai_key: Some(&stored),
                ..Default::default()
            },
        );
        assert!(batch.deferred.is_none());
        let answers = batch.response.unwrap();
        assert_eq!(answers[0]["result"]["structuredContent"]["title"], "Vase");
        assert_eq!(answers[1]["id"], 2);

        // what the provider refuses reaches the agent as the tool's error
        engine.set_ai_provider(Some(Arc::new(MockProvider::new(MockMode::Unauthorized))));
        std::fs::write(
            lib.path().join("Vase/README.txt"),
            "changed, so the cached answer no longer applies",
        )
        .unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        assert!(failure(ask(&mut engine, &vase, Some(&stored))).contains("rejected the API key"));
        assert!(failure(ask(&mut engine, "nope", Some(&stored))).contains("project not found"));
    }

    /// #102: a long tool tells the client how far it is, when the request carries a
    /// progress token and the shell can deliver.
    #[test]
    fn long_tools_report_progress_to_a_request_that_asks_for_it() {
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(lib.path().join("A")).unwrap();
        std::fs::create_dir_all(lib.path().join("B")).unwrap();
        std::fs::write(lib.path().join("A/part.stl"), b"solid the same part").unwrap();
        std::fs::write(lib.path().join("B/part.stl"), b"solid the same part").unwrap();
        std::fs::write(downloads.path().join("clip.stl"), b"solid clip").unwrap();
        std::fs::write(downloads.path().join("hook.stl"), b"solid hook").unwrap();
        let mut engine = Engine::open(data.path()).unwrap();
        engine.set_deleter(std::sync::Arc::new(|p: &Path| std::fs::remove_file(p)));
        engine
            .set_mcp_settings(McpSettings {
                allow_writes: true,
                import_dirs: vec![downloads.path().to_path_buf()],
                ..Default::default()
            })
            .unwrap();
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        let run = |e: &mut Engine, name: &str, args: Value, token: Option<Value>| {
            let mut notes: Vec<Value> = Vec::new();
            let mut sink = |v: Value| notes.push(v);
            let mut params = json!({ "name": name, "arguments": args });
            if let Some(t) = token {
                params["_meta"] = json!({ "progressToken": t });
            }
            let message = json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": params });
            let out = handle_with(
                e,
                &message,
                &mut Session {
                    notify: Some(&mut sink),
                    ..Default::default()
                },
            );
            (structured(&out.response.unwrap()), notes)
        };
        let rising = |notes: &[Value]| {
            notes
                .windows(2)
                .all(|w| w[0]["params"]["progress"].as_f64().unwrap() < w[1]["params"]["progress"].as_f64().unwrap())
        };

        // no token, no notifications: a client that did not ask gets nothing it did not ask for
        let fresh = tempfile::tempdir().unwrap();
        let mut quiet = Engine::open(fresh.path()).unwrap();
        let quiet_root = quiet.add_root(lib.path(), SyncMode::Manual).unwrap();
        quiet.scan_root(&quiet_root.id, |_| {}).unwrap();
        let (v, notes) = run(&mut quiet, "find_duplicates", json!({}), None);
        assert_eq!(v["hashed"], 2);
        assert!(notes.is_empty());

        // duplicates: the hashing step, in files, from nothing to all of them
        let (v, notes) = run(&mut engine, "find_duplicates", json!({}), Some(json!("tok-1")));
        assert_eq!(v["groups"].as_array().unwrap().len(), 1);
        assert_eq!(notes.len(), 2, "{notes:?}");
        for n in &notes {
            assert_eq!(n["jsonrpc"], "2.0");
            assert_eq!(n["method"], "notifications/progress");
            assert!(n.get("id").is_none(), "a notification carries no id");
            assert_eq!(n["params"]["progressToken"], "tok-1");
            assert_eq!(n["params"]["total"], 2.0);
        }
        assert_eq!(notes[0]["params"]["progress"], 0.0);
        assert_eq!(notes[1]["params"]["progress"], 2.0);
        assert_eq!(notes[1]["params"]["message"], "Hashing model files: 2 of 2");
        // nothing left to hash, nothing to report
        let (_, notes) = run(&mut engine, "find_duplicates", json!({}), Some(json!("tok-2")));
        assert!(notes.is_empty());

        // an import counts its items, twice when metadata follows; a numeric token comes back as sent
        let items = json!([
            { "source": downloads.path().join("clip.stl"), "action": "project", "name": "Clip" },
            { "source": downloads.path().join("hook.stl"), "action": "project", "name": "Hook" },
        ]);
        let (v, notes) = run(
            &mut engine,
            "execute_import",
            json!({ "root_id": root.id, "items": items }),
            Some(json!(7)),
        );
        assert_eq!(v["projects"], json!(["Clip", "Hook"]));
        assert!(!notes.is_empty());
        assert_eq!(notes[0]["params"]["progressToken"], 7);
        assert_eq!(notes[0]["params"]["progress"], 0.0);
        assert_eq!(notes[0]["params"]["total"], 4.0);
        assert_eq!(notes[0]["params"]["message"], "Importing Clip (1 of 2)");
        assert!(rising(&notes));

        // packing counts projects
        let ids = json!([format!("{}:Clip", root.id), format!("{}:Hook", root.id)]);
        let (v, notes) = run(&mut engine, "pack_projects", json!({ "project_ids": ids }), Some(json!("p")));
        assert_eq!(v["projects"].as_array().unwrap().len(), 2, "{v}");
        assert_eq!(notes[0]["params"]["total"], 2.0);
        assert!(notes[0]["params"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Packing project 1 of 2"));
        assert!(rising(&notes));
        assert!(notes.iter().all(|n| n["params"]["progress"].as_f64().unwrap() < 2.0));
        let (_, notes) = run(&mut engine, "unpack_projects", json!({ "project_ids": ids }), Some(json!("u")));
        assert!(notes[0]["params"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Unpacking project 1 of 2"));
        // a scan has no total to offer
        let (_, notes) = run(&mut engine, "scan_root", json!({ "root_id": root.id }), Some(json!("s")));
        assert!(notes.iter().all(|n| n["params"].get("total").is_none()));

        // what the shell asks before it opens a stream
        let call = |meta: Value| json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "find_duplicates", "_meta": meta } });
        assert!(wants_progress(&call(json!({ "progressToken": "t" }))));
        assert!(wants_progress(&call(json!({ "progressToken": 3 }))));
        assert!(!wants_progress(&call(json!({}))));
        assert!(!wants_progress(&call(json!({ "progressToken": null }))));
        assert!(!wants_progress(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping", "params": { "_meta": { "progressToken": "t" } } })
        ));
        assert!(
            !wants_progress(&json!([call(json!({ "progressToken": "t" }))])),
            "batches answer in one piece"
        );
    }

    #[test]
    fn progress_rises_and_is_not_sent_more_often_than_a_client_can_use() {
        let mut notes: Vec<Value> = Vec::new();
        let mut sink = |v: Value| notes.push(v);
        let mut p = Progress::new(Some(json!("t")), Some(&mut sink));
        p.report(0.0, Some(10.0), || "start".into());
        p.report(1.0, Some(10.0), || "too soon".into());
        p.sent_at = Some(std::time::Instant::now() - PROGRESS_EVERY);
        p.report(2.0, Some(10.0), || "later".into());
        p.sent_at = Some(std::time::Instant::now() - PROGRESS_EVERY);
        p.report(2.0, Some(10.0), || "not a step forward".into());
        p.report(1.5, Some(10.0), || "backwards".into());
        p.report(10.0, Some(10.0), || "done is always said".into());
        let said: Vec<&str> = notes.iter().map(|n| n["params"]["message"].as_str().unwrap()).collect();
        assert_eq!(said, ["start", "later", "done is always said"]);
        // without a token or without a way to deliver, nothing happens
        let mut none = Progress::new(None, None);
        none.report(1.0, None, || unreachable!("the message is not even built"));
    }

    /// #103: every writing call that changed something leaves a line in the journal the
    /// window shows: which tool, which projects, when. Reading, dry runs and refused or
    /// failed calls leave none.
    #[test]
    fn what_an_agent_changes_is_written_into_the_journal() {
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        touch(&lib.path().join("Dragon/dragon.stl"), 10);
        touch(&lib.path().join("Vase/vase.stl"), 20);
        std::fs::write(downloads.path().join("clip.stl"), b"solid clip").unwrap();
        let mut engine = Engine::open(data.path()).unwrap();
        engine.set_deleter(std::sync::Arc::new(|p: &Path| {
            if p.is_dir() {
                std::fs::remove_dir_all(p)
            } else {
                std::fs::remove_file(p)
            }
        }));
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        let dragon = format!("{}:Dragon", root.id);
        let vase = format!("{}:Vase", root.id);
        let journal = |e: &Engine| e.mcp_audit(50, 0).unwrap();
        let titles = |entry: &crate::audit::AuditEntry| entry.projects.iter().map(|p| p.title.clone()).collect::<Vec<_>>();

        // refused (writes are off), reading and unknown tools: nothing to record
        call(
            &mut engine,
            1,
            "update_metadata",
            json!({ "project_id": dragon, "creator": "Agent" }),
        );
        call(&mut engine, 2, "get_project", json!({ "project_id": dragon }));
        call(&mut engine, 3, "scan_root", json!({ "root_id": root.id }));
        call(&mut engine, 4, "no_such_tool", json!({}));
        assert_eq!(journal(&engine).total, 0);

        engine
            .set_mcp_settings(McpSettings {
                allow_writes: true,
                allow_deletes: true,
                import_dirs: vec![downloads.path().to_path_buf()],
                ..Default::default()
            })
            .unwrap();
        let before = time::OffsetDateTime::now_utc();
        let (r, _) = call(
            &mut engine,
            5,
            "update_metadata",
            json!({ "project_id": dragon, "creator": "Agent", "tags": ["dragon"] }),
        );
        structured(&r);
        let page = journal(&engine);
        assert_eq!(page.total, 1);
        let entry = &page.entries[0];
        assert_eq!(entry.tool, "update_metadata");
        assert_eq!(
            entry.projects,
            [AuditProject {
                id: dragon.clone(),
                title: "Dragon".into()
            }]
        );
        assert_eq!(entry.project_count, 1);
        assert_eq!(entry.args["creator"], "Agent");
        assert_eq!(entry.failed, 0);
        assert!(entry.at >= before && entry.at <= time::OffsetDateTime::now_utc());

        // a failed call and a dry run changed nothing
        let (r, _) = call(
            &mut engine,
            6,
            "update_metadata",
            json!({ "project_id": "nope", "creator": "Agent" }),
        );
        assert_eq!(r["result"]["isError"], true);
        structured(&call(&mut engine, 7, "delete_project", json!({ "project_id": vase, "dry_run": true })).0);
        structured(&call(&mut engine, 8, "remove_empty_folders", json!({ "root_id": root.id })).0);
        assert_eq!(journal(&engine).total, 1);

        // many projects in one call, one of them unknown: named as far as they exist, the failure counted
        let (r, _) = call(
            &mut engine,
            9,
            "batch_update",
            json!({ "project_ids": [dragon, vase, "nope"], "add_tags": ["checked"] }),
        );
        assert_eq!(structured(&r)["updated"], 2);
        let entry = journal(&engine).entries.remove(0);
        assert_eq!(entry.tool, "batch_update");
        assert_eq!(titles(&entry), ["Dragon", "Vase"]);
        assert_eq!(entry.failed, 1);

        // a rename gives the project a new id: the journal names it as it can be found now
        structured(
            &call(
                &mut engine,
                10,
                "rename_project",
                json!({ "project_id": vase, "new_name": "Tall Vase" }),
            )
            .0,
        );
        let entry = journal(&engine).entries.remove(0);
        assert_eq!(
            entry.projects,
            [AuditProject {
                id: format!("{}:Tall Vase", root.id),
                title: "Tall Vase".into()
            }]
        );
        assert_eq!(entry.args["new_name"], "Tall Vase");

        // what a tool created is named from its result
        let (r, _) = call(
            &mut engine,
            11,
            "execute_import",
            json!({ "root_id": root.id, "items": [{ "source": downloads.path().join("clip.stl"), "action": "project", "name": "Clip" }] }),
        );
        structured(&r);
        let entry = journal(&engine).entries.remove(0);
        assert_eq!(entry.tool, "execute_import");
        assert_eq!(
            entry.projects,
            [AuditProject {
                id: format!("{}:Clip", root.id),
                title: "Clip".into()
            }]
        );

        // a deleted project keeps the name it had
        structured(&call(&mut engine, 12, "delete_project", json!({ "project_id": dragon })).0);
        let page = journal(&engine);
        assert_eq!(page.entries[0].tool, "delete_project");
        assert_eq!(titles(&page.entries[0]), ["Dragon"]);
        assert!(engine.get_project(&dragon).is_err());
        // newest first, and the file is app data, not library content
        let tools: Vec<&str> = page.entries.iter().map(|e| e.tool.as_str()).collect();
        assert_eq!(
            tools,
            [
                "delete_project",
                "execute_import",
                "rename_project",
                "batch_update",
                "update_metadata"
            ]
        );
        assert!(data.path().join(crate::audit::AUDIT_FILE).is_file());

        engine.clear_mcp_audit().unwrap();
        assert_eq!(journal(&engine).total, 0);
        assert!(
            lib.path().join("Tall Vase/vase.stl").is_file(),
            "clearing the history touches no library"
        );
    }

    #[test]
    fn resource_lists_page_with_a_cursor() {
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        for i in 0..(RESOURCE_PAGE + 5) {
            touch(&lib.path().join(format!("P{i:03}/part.stl")), 4);
        }
        let mut engine = Engine::open(data.path()).unwrap();
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        let first = rpc(&mut engine, "resources/list", json!({}));
        assert_eq!(first["result"]["resources"].as_array().unwrap().len(), RESOURCE_PAGE as usize);
        let cursor = first["result"]["nextCursor"].clone();
        assert!(cursor.is_string());
        let second = rpc(&mut engine, "resources/list", json!({ "cursor": cursor }));
        assert_eq!(second["result"]["resources"].as_array().unwrap().len(), 5);
        assert!(second["result"].get("nextCursor").is_none());
        assert_eq!(second["result"]["resources"][0]["title"], "P100");
    }

    #[test]
    fn write_tools_follow_the_switch() {
        let data = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(data.path()).unwrap();
        let list = |e: &mut Engine| {
            handle(e, &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
                .response
                .unwrap()["result"]["tools"]
                .as_array()
                .unwrap()
                .len()
        };
        let read_only = list(&mut engine);
        assert!(read_only >= 13);
        let (r, changes) = call(&mut engine, 2, "update_metadata", json!({ "project_id": "x", "creator": "y" }));
        assert_eq!(r["result"]["isError"], true);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("writes are off"));
        assert!(changes.is_empty());
        engine
            .set_mcp_settings(McpSettings {
                allow_writes: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(list(&mut engine), read_only + 14);
        let (r, _) = call(&mut engine, 3, "no_such_tool", json!({}));
        assert_eq!(r["error"]["code"], -32602);
        // deleting needs the third switch, which needs writes
        let (r, _) = call(&mut engine, 4, "delete_project", json!({ "project_id": "x" }));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("deleting is off"));
        engine
            .set_mcp_settings(McpSettings {
                allow_writes: false,
                allow_deletes: true,
                ..Default::default()
            })
            .unwrap();
        assert!(!engine.mcp_settings().allow_deletes, "deletes never stay on without writes");
        engine
            .set_mcp_settings(McpSettings {
                allow_writes: true,
                allow_deletes: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(list(&mut engine), read_only + 18);
    }

    /// LIB-9 over MCP: a zip download is added packed, read in place, unpacked and packed again.
    #[test]
    fn packed_projects_over_mcp() {
        use crate::model::SyncMode;
        use std::io::Write;
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        touch(&lib.path().join("Existing/part.stl"), 10);
        let zip_path = downloads.path().join("Cable Clip.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        let o = zip::write::SimpleFileOptions::default();
        for (name, body) in [
            ("Cable Clip/clip.stl", &b"solid clip clip clip"[..]),
            ("Cable Clip/README.md", b"by PrintTools\nCC0\n"),
        ] {
            zip.start_file(name, o).unwrap();
            zip.write_all(body).unwrap();
        }
        zip.finish().unwrap();
        let mut engine = Engine::open(data.path()).unwrap();
        engine.set_deleter(std::sync::Arc::new(|p: &Path| {
            if p.is_dir() {
                std::fs::remove_dir_all(p)
            } else {
                std::fs::remove_file(p)
            }
        }));
        engine
            .set_mcp_settings(McpSettings {
                enabled: true,
                allow_writes: true,
                import_dirs: vec![downloads.path().to_path_buf()],
                ..Default::default()
            })
            .unwrap();
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        let id = format!("{}:Cable Clip", root.id);

        let (r, changes) = call(
            &mut engine,
            1,
            "execute_import",
            json!({ "root_id": root.id, "items": [{ "source": zip_path, "action": "packed", "name": "Cable Clip" }] }),
        );
        let v = structured(&r);
        assert_eq!(v["packed"], json!(["Cable Clip"]));
        assert_eq!(v["metadata_written"], 1);
        assert!(!changes.is_empty());
        assert!(zip_path.is_file(), "the default policy over MCP leaves the download where it is");
        assert!(lib.path().join("Cable Clip/Cable Clip.zip").is_file());
        assert!(!lib.path().join("Cable Clip/clip.stl").exists());

        let (r, _) = call(&mut engine, 2, "get_project", json!({ "project_id": id }));
        let v = structured(&r);
        assert_eq!(v["packed"], "Cable Clip.zip");
        assert_eq!(v["creator"], "PrintTools");
        assert!(v["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["rel_path"] == "Cable Clip.zip/Cable Clip/clip.stl"));
        let (r, _) = call(&mut engine, 3, "search_projects", json!({ "text": "clip" }));
        assert_eq!(structured(&r)["projects"][0]["packed"], true);
        let (r, _) = call(
            &mut engine,
            4,
            "read_project_file",
            json!({ "project_id": id, "rel_path": "Cable Clip.zip/Cable Clip/README.md" }),
        );
        assert!(structured(&r)["text"].as_str().unwrap().contains("PrintTools"));
        let (r, _) = call(
            &mut engine,
            5,
            "move_files",
            json!({ "project_id": id, "rel_paths": ["Cable Clip.zip/Cable Clip/clip.stl"], "dest_rel": "Elsewhere" }),
        );
        assert!(
            r["result"]["structuredContent"]["failed"][0]["message"]
                .as_str()
                .unwrap()
                .contains("unpack the project first"),
            "{r}"
        );

        let (r, changes) = call(&mut engine, 6, "unpack_projects", json!({ "project_ids": [id], "dry_run": true }));
        assert_eq!(structured(&r)["projects"][0]["entries"].as_array().unwrap().len(), 2);
        assert!(changes.is_empty());
        let (r, _) = call(&mut engine, 7, "unpack_projects", json!({ "project_ids": [id] }));
        let v = structured(&r);
        assert!(v["projects"][0]["packed"].is_null());
        assert!(lib.path().join("Cable Clip/clip.stl").is_file());
        assert!(!lib.path().join("Cable Clip/Cable Clip.zip").exists());

        let (r, _) = call(
            &mut engine,
            8,
            "pack_projects",
            json!({ "project_ids": [id, format!("{}:Existing", root.id)], "dry_run": true }),
        );
        assert_eq!(structured(&r)["projects"][0]["would_pack"], json!(["clip.stl"]));
        let (r, changes) = call(&mut engine, 9, "pack_projects", json!({ "project_ids": [id] }));
        let v = structured(&r);
        assert_eq!(v["projects"][0]["packed"], "Cable Clip.zip");
        assert_eq!(v["failed"], json!([]));
        assert!(matches!(&changes[0], Change::Library { reason, .. } if reason == "pack"));
        assert!(!lib.path().join("Cable Clip/clip.stl").exists());
        assert!(lib.path().join("Cable Clip/README.md").is_file(), "only models are packed");
    }

    /// The case from #58: a library sorted by creator with a shared folder, ids in titles,
    /// mixed tag formats and a license outside the list.
    #[test]
    fn conventions_reach_the_agent_and_organize_fixes_what_it_can() {
        use crate::model::SyncMode;
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        let w = |p: &str, bytes: &[u8]| {
            let path = lib.path().join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        w("unsorted/Baby Rose/rose.stl", b"solid");
        w(
            "unsorted/Baby Rose/project.yaml",
            b"metadata:\n  creator: Cinderwing3D\n  tags: [Print In Place, dragon]\n  license: CC-BY-ND-4.0\n",
        );
        w("unsorted/Cinder Snake/snake.stl", b"solid");
        w("unsorted/Cinder Snake/project.yaml", b"metadata:\n  creator: Cinderwing3D\n");
        w("Cinderwing3D/Jellyfish/jelly.stl", b"solid");
        w("Cinderwing3D/Jellyfish/project.yaml", b"metadata:\n  creator: Cinderwing3D\n");
        w("Small screws organizer - 6277078/box.stl", b"solid");
        w(
            "Small screws organizer - 6277078/project.yaml",
            b"metadata:\n  creator: One Hit Wonder\n",
        );
        w("Mystery/thing.stl", b"solid");
        let mut engine = Engine::open(data.path()).unwrap();
        engine
            .set_mcp_settings(McpSettings {
                enabled: true,
                allow_writes: true,
                ..Default::default()
            })
            .unwrap();
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        let id = |rel: &str| format!("{}:{rel}", root.id);

        // no file: nothing in the instructions, nothing to check
        let init = |e: &mut Engine| {
            handle(e, &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }))
                .response
                .unwrap()["result"]["instructions"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(!init(&mut engine).contains("Conventions for"));
        let (r, _) = call(&mut engine, 2, "check_conventions", json!({ "root_id": root.id }));
        assert_eq!(structured(&r)["deviations"], json!([]));
        let (r, _) = call(&mut engine, 3, "get_conventions", json!({}));
        assert!(structured(&r)["roots"][0]["conventions"].is_null());

        // a broken file is reported, not ignored silently
        std::fs::create_dir_all(lib.path().join(".meshkeep")).unwrap();
        std::fs::write(
            lib.path().join(".meshkeep/conventions.yaml"),
            b"layout:\n  pattern: \"{creator}\"\n",
        )
        .unwrap();
        assert!(init(&mut engine).contains("invalid and ignored"));
        let (r, _) = call(&mut engine, 4, "get_conventions", json!({ "root_id": root.id }));
        assert!(structured(&r)["roots"][0]["error"].as_str().unwrap().contains("{title}"));
        let (r, _) = call(&mut engine, 5, "check_conventions", json!({ "root_id": root.id }));
        assert_eq!(r["result"]["isError"], true);

        // the real rules: survive a rescan, reach the agent, name every deviation
        let text = "layout:\n  pattern: \"{creator}/{title}\"\n  shared_folder: Misc\n  shared_threshold: 2\n  unknown_creator: Misc\ntitles:\n  strip: [thingiverse_id]\nmetadata:\n  tags: { case: lower, separator: \"-\" }\n  license_default: Personal use\n  licenses: [CC0-1.0, CC-BY-4.0, Personal use]\nnotes: |\n  Keep collections together.\n";
        engine.set_conventions_text(&root.id, text).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        let ins = init(&mut engine);
        assert!(ins.contains("Conventions for the library at"), "{ins}");
        assert!(ins.contains("Keep collections together"));
        let (r, _) = call(&mut engine, 6, "check_conventions", json!({ "root_id": root.id }));
        let v = structured(&r);
        assert_eq!(v["checked"], 5);
        let kinds: Vec<(String, String, String)> = v["deviations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| {
                (
                    d["kind"].as_str().unwrap().to_string(),
                    d["rel_path"].as_str().unwrap().to_string(),
                    d["expected"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert!(
            kinds.contains(&("folder".into(), "unsorted/Baby Rose".into(), "Cinderwing3D/Baby Rose".into())),
            "{kinds:?}"
        );
        assert!(kinds.contains(&("folder".into(), "unsorted/Cinder Snake".into(), "Cinderwing3D/Cinder Snake".into())));
        assert!(
            kinds.contains(&(
                "folder".into(),
                "Small screws organizer - 6277078".into(),
                "Misc/Small screws organizer - 6277078".into()
            )),
            "one project: shared folder"
        );
        assert!(
            kinds.contains(&("folder".into(), "Mystery".into(), "Misc/Mystery".into())),
            "no creator: unknown folder"
        );
        assert!(kinds.contains(&(
            "title".into(),
            "Small screws organizer - 6277078".into(),
            "Small screws organizer".into()
        )));
        assert!(kinds.contains(&("tags".into(), "unsorted/Baby Rose".into(), "dragon, print-in-place".into())));
        assert!(kinds.contains(&("license".into(), "unsorted/Baby Rose".into(), "Personal use".into())));
        assert!(!kinds.iter().any(|k| k.1 == "Cinderwing3D/Jellyfish"), "already where it belongs");

        // tag rules apply on every write, not only in organize
        let (r, _) = call(
            &mut engine,
            7,
            "update_metadata",
            json!({ "project_id": id("Cinderwing3D/Jellyfish"), "add_tags": ["Sea Life"] }),
        );
        assert_eq!(structured(&r)["tags"], json!(["sea-life"]));

        // the plan, then the fix: licenses stay for a person
        let (r, changes) = call(&mut engine, 8, "organize", json!({ "root_id": root.id, "dry_run": true }));
        let v = structured(&r);
        assert_eq!(v["planned"].as_array().unwrap().len(), 6);
        assert_eq!(v["skipped"][0]["kind"], "license");
        assert!(changes.is_empty());
        assert!(lib.path().join("unsorted/Baby Rose").is_dir());
        let (r, changes) = call(&mut engine, 9, "organize", json!({ "root_id": root.id }));
        let v = structured(&r);
        assert_eq!(v["applied"].as_array().unwrap().len(), 6, "{v}");
        assert_eq!(v["failed"], json!([]));
        assert!(!changes.is_empty());
        assert!(lib.path().join("Cinderwing3D/Baby Rose/rose.stl").is_file());
        assert!(lib.path().join("Misc/Mystery/thing.stl").is_file());
        assert!(
            lib.path().join("Misc/Small screws organizer - 6277078/box.stl").is_file(),
            "folders keep their names; only the title is cleaned"
        );
        let organizer = engine.get_project(&id("Misc/Small screws organizer - 6277078")).unwrap();
        assert_eq!(organizer.title, "Small screws organizer");
        let rose = engine.get_project(&id("Cinderwing3D/Baby Rose")).unwrap();
        assert_eq!(rose.tags, vec!["dragon", "print-in-place"]);
        assert_eq!(rose.license.as_deref(), Some("CC-BY-ND-4.0"), "not touched");
        let (r, _) = call(&mut engine, 10, "check_conventions", json!({ "root_id": root.id }));
        let left = structured(&r)["deviations"].as_array().unwrap().len();
        assert_eq!(left, 1, "only the license remains");
        // an empty text removes the file again
        engine.set_conventions_text(&root.id, "  ").unwrap();
        assert!(engine.conventions(&root.id).unwrap().is_none());
    }

    /// The case from #57: a creator's collection holds loose models that also exist as
    /// single, described projects; an old folder stays behind empty after a move.
    #[test]
    fn duplicates_files_and_empty_folders_can_be_cleaned_up_over_mcp() {
        use crate::model::SyncMode;
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        let w = |p: &str, bytes: &[u8]| {
            let path = lib.path().join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        w("Cinderwing3D/_cinderwing/rose.stl", b"ROSE-ROSE-ROSE");
        w("Cinderwing3D/_cinderwing/snake.stl", b"SNAKE-SNAKE-SNAKE-SNAKE");
        w("Cinderwing3D/_cinderwing/unique.stl", b"ONLY-HERE-ONLY-HERE");
        w("Cinderwing3D/_cinderwing/README.txt", b"all my dragons");
        w("Cinderwing3D/Baby Rose/rose.stl", b"ROSE-ROSE-ROSE");
        w(
            "Cinderwing3D/Baby Rose/project.yaml",
            b"metadata:\n  creator: Cinderwing3D\n  source_url: https://www.printables.com/model/1-baby-rose\n",
        );
        w("Cinderwing3D/Cinder Snake/snake.stl", b"SNAKE-SNAKE-SNAKE-SNAKE");
        w("Cinderwing3D/Cinder Snake/project.yaml", b"metadata:\n  creator: Cinderwing3D\n");
        w("unsorted/unsorted 2/Vase/vase.stl", b"VASE-VASE-VASE");
        w("unsorted/keep me/notes.txt", b"not a project, but not empty either");
        let mut engine = Engine::open(data.path()).unwrap();
        engine.set_deleter(std::sync::Arc::new(|p: &Path| {
            if p.is_dir() {
                std::fs::remove_dir_all(p)
            } else {
                std::fs::remove_file(p)
            }
        }));
        engine
            .set_mcp_settings(McpSettings {
                enabled: true,
                allow_writes: true,
                allow_deletes: true,
                ..Default::default()
            })
            .unwrap();
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        let id = |rel: &str| format!("{}:{rel}", root.id);
        let coll = id("Cinderwing3D/_cinderwing");

        // the report names the shared files per member
        let (r, _) = call(&mut engine, 1, "find_duplicates", json!({}));
        let v = structured(&r);
        assert_eq!(v["groups"].as_array().unwrap().len(), 1);
        let members = v["groups"][0]["members"].as_array().unwrap();
        let c = members.iter().find(|m| m["id"] == coll).unwrap();
        assert_eq!(c["covers"].as_array().unwrap().len(), 2);
        assert_eq!(c["shared"].as_array().unwrap().len(), 2);
        assert_eq!(c["shared"][0]["rel_path"], "rose.stl");
        assert_eq!(c["shared"][0]["also_in"], json!([id("Cinderwing3D/Baby Rose")]));

        // dry runs change nothing
        let (r, changes) = call(
            &mut engine,
            2,
            "resolve_duplicates",
            json!({ "keep_project_id": coll, "dry_run": true }),
        );
        assert_eq!(structured(&r)["would_trash"].as_array().unwrap().len(), 2);
        assert!(changes.is_empty());
        assert!(lib.path().join("Cinderwing3D/Baby Rose/rose.stl").is_file());
        let (r, _) = call(
            &mut engine,
            3,
            "resolve_duplicates",
            json!({ "keep_project_id": id("Cinderwing3D/Baby Rose") }),
        );
        assert!(r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("covers no other project"));

        // thin the collection instead: the two shared files go, the unique one and the singles stay
        let (r, _) = call(
            &mut engine,
            4,
            "remove_shared_files",
            json!({ "project_id": coll, "dry_run": true }),
        );
        let v = structured(&r);
        assert_eq!(v["would_trash"].as_array().unwrap().len(), 2);
        assert_eq!(v["project_dropped"], false);
        let (r, changes) = call(&mut engine, 5, "remove_shared_files", json!({ "project_id": coll }));
        let v = structured(&r);
        assert_eq!(v["trashed"].as_array().unwrap().len(), 2);
        assert_eq!(v["project_dropped"], false);
        assert_eq!(changes, vec![Change::Project(coll.clone())]);
        assert!(!lib.path().join("Cinderwing3D/_cinderwing/rose.stl").exists());
        assert!(lib.path().join("Cinderwing3D/_cinderwing/unique.stl").is_file());
        assert!(lib.path().join("Cinderwing3D/Baby Rose/rose.stl").is_file());
        assert_eq!(engine.get_project(&coll).unwrap().model_count, 1);
        let (r, _) = call(&mut engine, 6, "find_duplicates", json!({}));
        assert_eq!(structured(&r)["groups"].as_array().unwrap().len(), 0);

        // take the last loose model out into its own project; the collection is left without
        // models and without a sidecar, so it is dropped
        let (r, _) = call(
            &mut engine,
            7,
            "move_files",
            json!({ "project_id": coll, "rel_paths": ["unique.stl", "nope.stl"], "dest_rel": "Cinderwing3D/Unique", "dry_run": true }),
        );
        assert_eq!(r["result"]["isError"], true, "dry run checks the files exist");
        let (r, _) = call(
            &mut engine,
            8,
            "move_files",
            json!({ "project_id": coll, "rel_paths": ["unique.stl"], "dest_rel": "Cinderwing3D/Baby Rose/inner" }),
        );
        assert!(r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("inside another project"));
        let (r, changes) = call(
            &mut engine,
            9,
            "move_files",
            json!({ "project_id": coll, "rel_paths": ["unique.stl", "README.txt"], "dest_rel": "Cinderwing3D/Unique" }),
        );
        let v = structured(&r);
        assert_eq!(v["moved"], json!(["unique.stl", "README.txt"]));
        assert_eq!(v["source_dropped"], true);
        assert_eq!(v["dest"]["rel_path"], "Cinderwing3D/Unique");
        assert!(changes
            .iter()
            .any(|c| matches!(c, Change::Library { reason, .. } if reason == "delete")));
        assert!(engine.get_project(&coll).is_err());
        assert!(lib.path().join("Cinderwing3D/Unique/unique.stl").is_file());
        assert_eq!(engine.get_project(&id("Cinderwing3D/Unique")).unwrap().model_count, 1);

        // a single file to the trash, then the project; project.yaml and the root are refused
        let (r, _) = call(
            &mut engine,
            10,
            "delete_file",
            json!({ "project_id": id("Cinderwing3D/Baby Rose"), "rel_path": "project.yaml" }),
        );
        assert_eq!(r["result"]["isError"], true);
        let (r, _) = call(
            &mut engine,
            11,
            "delete_file",
            json!({ "project_id": id("Cinderwing3D/Unique"), "rel_path": "README.txt" }),
        );
        assert_eq!(structured(&r)["project_dropped"], false);
        let (r, _) = call(
            &mut engine,
            12,
            "delete_project",
            json!({ "project_id": id("Cinderwing3D/Unique"), "dry_run": true }),
        );
        assert_eq!(structured(&r)["files"], 1);
        assert!(lib.path().join("Cinderwing3D/Unique").is_dir());
        let (r, _) = call(
            &mut engine,
            13,
            "delete_project",
            json!({ "project_id": id("Cinderwing3D/Unique") }),
        );
        assert!(structured(&r)["trashed"][0].as_str().unwrap().ends_with("Unique"));
        assert!(!lib.path().join("Cinderwing3D/Unique").exists());

        // moving the vase out leaves `unsorted/unsorted 2` empty; `keep me` has a file and stays
        let (r, _) = call(
            &mut engine,
            14,
            "move_projects",
            json!({ "project_ids": [id("unsorted/unsorted 2/Vase")], "dest_root": root.id, "dest_rel": "Vases" }),
        );
        assert_eq!(structured(&r)["moved"][0]["rel_path"], "Vases/Vase");
        let (r, _) = call(
            &mut engine,
            15,
            "remove_empty_folders",
            json!({ "root_id": root.id, "dry_run": true }),
        );
        // the emptied collection folder is listed too; `keep me` holds a file and is not
        assert_eq!(
            structured(&r)["folders"],
            json!(["Cinderwing3D/_cinderwing", "unsorted/unsorted 2"])
        );
        assert!(lib.path().join("unsorted/unsorted 2").is_dir());
        let (r, changes) = call(&mut engine, 16, "remove_empty_folders", json!({ "root_id": root.id }));
        assert_eq!(
            structured(&r)["folders"],
            json!(["Cinderwing3D/_cinderwing", "unsorted/unsorted 2"])
        );
        assert!(!changes.is_empty());
        assert!(!lib.path().join("Cinderwing3D/_cinderwing").exists());
        assert!(lib.path().join("Cinderwing3D").is_dir(), "still holds projects");
        assert!(!lib.path().join("unsorted/unsorted 2").exists());
        assert!(lib.path().join("unsorted/keep me/notes.txt").is_file());
        let (r, _) = call(&mut engine, 17, "remove_empty_folders", json!({ "root_id": root.id, "rel": "../" }));
        assert_eq!(r["result"]["isError"], true);
    }

    #[test]
    fn search_get_and_update_through_tools() {
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        touch(&lib.path().join("Rose/Cinderwing3D Baby Rose.stl"), 10);
        std::fs::write(
            lib.path().join("Rose/README.txt"),
            b"Designed by Cinderwing3D\nLicense: CC BY-NC-SA 4.0\nhttps://www.printables.com/model/1234567-baby-rose-dragon\n",
        )
        .unwrap();
        touch(&lib.path().join("Bins/bin.stl"), 10);
        std::fs::write(
            lib.path().join("Bins/project.yaml"),
            b"metadata:\n  creator: Zack\n  tags: [gridfinity]\n",
        )
        .unwrap();
        let mut engine = Engine::open(data.path()).unwrap();
        engine
            .set_mcp_settings(McpSettings {
                enabled: true,
                allow_writes: true,
                ..Default::default()
            })
            .unwrap();
        assert!(engine.mcp_settings().token.starts_with("mk_"), "enabling mints a token");
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();

        let (r, _) = call(&mut engine, 1, "list_roots", json!({}));
        assert_eq!(structured(&r)["roots"][0]["id"], root.id);
        let (r, _) = call(&mut engine, 2, "search_projects", json!({ "missing": ["creator"] }));
        let found = structured(&r);
        assert_eq!(found["projects"].as_array().unwrap().len(), 1);
        assert_eq!(found["projects"][0]["rel_path"], "Rose");
        assert!(found["next_offset"].is_null());
        let (r, _) = call(&mut engine, 3, "search_projects", json!({ "tags": ["gridfinity"] }));
        assert_eq!(structured(&r)["projects"][0]["rel_path"], "Bins");
        let (r, _) = call(&mut engine, 4, "search_projects", json!({ "limit": 1 }));
        assert_eq!(structured(&r)["next_offset"], 1);

        let rose = format!("{}:Rose", root.id);
        let (r, _) = call(&mut engine, 5, "get_project", json!({ "project_id": rose }));
        let v = structured(&r);
        assert_eq!(v["hints"]["creator"][0]["value"], "Cinderwing3D");
        assert_eq!(v["hints"]["license"][0]["value"], "CC-BY-NC-SA-4.0");
        assert_eq!(v["model_page_url"], "https://www.printables.com/model/1234567-baby-rose-dragon");
        assert_eq!(v["files"].as_array().unwrap().len(), 2);
        let (r, _) = call(
            &mut engine,
            6,
            "read_project_file",
            json!({ "project_id": rose, "rel_path": "README.txt" }),
        );
        assert!(structured(&r)["text"].as_str().unwrap().contains("Designed by"));
        let (r, _) = call(
            &mut engine,
            7,
            "read_project_file",
            json!({ "project_id": rose, "rel_path": "../Bins/bin.stl" }),
        );
        assert_eq!(r["result"]["isError"], true, "no escaping the project");
        // pages are off until the user says so
        let (r, _) = call(&mut engine, 8, "fetch_model_page", json!({ "project_id": rose }));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("Settings"));
        // the same switch guards the cover picture; with it on, the picture lands in the project
        let (r, changes) = call(&mut engine, 80, "set_page_thumbnail", json!({ "project_id": rose }));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("Settings"));
        assert!(changes.is_empty());
        engine
            .set_network_settings(crate::settings::NetworkSettings { fetch_model_pages: true })
            .unwrap();
        engine.set_page_fetcher(Box::new(|_| {
            Ok(r#"<meta property="og:image" content="https://media.printables.com/media/prints/1/images/1.jpg">"#.to_string())
        }));
        engine.set_image_fetcher(Box::new(|_| Ok(vec![0xFF, 0xD8, 0xFF, 0xE0, 9])));
        let (r, changes) = call(&mut engine, 81, "set_page_thumbnail", json!({ "project_id": rose }));
        assert_eq!(structured(&r)["id"], rose);
        assert_eq!(changes, vec![Change::Project(rose.clone())]);
        assert!(lib.path().join("Rose/.meshkeep/cover.jpg").is_file());
        engine.set_thumbnail_image(&rose, None).unwrap();
        engine
            .set_network_settings(crate::settings::NetworkSettings { fetch_model_pages: false })
            .unwrap();

        let (r, changes) = call(
            &mut engine,
            9,
            "update_metadata",
            json!({ "project_id": rose, "creator": "Cinderwing3D", "license": "CC-BY-NC-SA-4.0", "add_tags": ["Dragon", "articulated"] }),
        );
        let v = structured(&r);
        assert_eq!(v["creator"], "Cinderwing3D");
        assert_eq!(v["tags"], json!(["articulated", "dragon"]));
        assert_eq!(changes, vec![Change::Project(rose.clone())]);
        let (r, _) = call(
            &mut engine,
            10,
            "update_metadata",
            json!({ "project_id": rose, "remove_tags": ["dragon"], "creator": "" }),
        );
        let v = structured(&r);
        assert_eq!(v["tags"], json!(["articulated"]));
        assert!(v["creator"].is_null());
        let text = std::fs::read_to_string(lib.path().join("Rose/project.yaml")).unwrap();
        assert!(text.contains("CC-BY-NC-SA-4.0"), "{text}");
        let (r, _) = call(&mut engine, 11, "search_projects", json!({ "missing": ["creator"] }));
        assert_eq!(
            structured(&r)["projects"].as_array().unwrap().len(),
            1,
            "Rose lost its creator again"
        );

        let (r, _) = call(
            &mut engine,
            12,
            "batch_update",
            json!({ "project_ids": [rose, format!("{}:Bins", root.id)], "add_tags": ["print-in-place"] }),
        );
        assert_eq!(structured(&r)["updated"], 2);
        let (r, _) = call(&mut engine, 13, "set_favorite", json!({ "project_id": rose, "favorite": true }));
        assert_eq!(structured(&r)["favorite"], true);
        let (r, _) = call(
            &mut engine,
            14,
            "add_to_collection",
            json!({ "name": "Dragons", "project_ids": [rose] }),
        );
        assert_eq!(structured(&r)["projects"], 1);
        let (r, _) = call(&mut engine, 15, "list_collections", json!({}));
        assert_eq!(structured(&r)["collections"][0]["name"], "Dragons");
        let (r, _) = call(&mut engine, 16, "library_stats", json!({}));
        assert_eq!(structured(&r)["favorites"], 1);
    }

    #[test]
    fn imports_stay_inside_the_allowed_folders() {
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        touch(&lib.path().join("Existing/part.stl"), 10);
        touch(&downloads.path().join("Cable Clip/clip.stl"), 10);
        std::fs::write(downloads.path().join("Cable Clip/README.md"), b"by PrintTools\nCC0\n").unwrap();
        touch(&downloads.path().join("hook.stl"), 10);
        touch(&downloads.path().join("notes.txt"), 10);
        touch(&elsewhere.path().join("secret.stl"), 10);
        let mut engine = Engine::open(data.path()).unwrap();
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();

        let (r, _) = call(&mut engine, 1, "list_import_folder", json!({}));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("no import folders"));
        engine
            .set_mcp_settings(McpSettings {
                enabled: true,
                allow_writes: true,
                import_dirs: vec![downloads.path().to_path_buf()],
                ..Default::default()
            })
            .unwrap();
        let (r, _) = call(&mut engine, 2, "list_import_folder", json!({}));
        let v = structured(&r);
        let kinds: Vec<(String, String)> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["name"].as_str().unwrap().to_string(), e["kind"].as_str().unwrap().to_string()))
            .collect();
        assert!(kinds.contains(&("Cable Clip".into(), "folder".into())), "{kinds:?}");
        assert!(kinds.contains(&("hook.stl".into(), "model".into())));
        assert!(kinds.contains(&("notes.txt".into(), "file".into())));
        let (r, _) = call(&mut engine, 3, "list_import_folder", json!({ "path": elsewhere.path() }));
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("outside"));
        let (r, _) = call(
            &mut engine,
            4,
            "analyze_import",
            json!({ "paths": [elsewhere.path().join("secret.stl")] }),
        );
        assert_eq!(r["result"]["isError"], true);

        let clip = downloads.path().join("Cable Clip");
        let (r, _) = call(
            &mut engine,
            5,
            "analyze_import",
            json!({ "paths": [clip, downloads.path().join("hook.stl")] }),
        );
        let items = structured(&r);
        assert_eq!(items["items"][0]["hints"]["creator"], "PrintTools");
        assert_eq!(items["items"][0]["hints"]["license"], "CC0-1.0");
        let (r, changes) = call(
            &mut engine,
            6,
            "execute_import",
            json!({ "root_id": root.id, "items": [{ "source": clip, "action": "project", "name": "Cable Clip" }, { "source": downloads.path().join("hook.stl"), "action": "inbox" }] }),
        );
        let v = structured(&r);
        assert_eq!(v["projects"], json!(["Cable Clip"]));
        assert_eq!(v["inbox_files"], 1);
        assert_eq!(v["metadata_written"], 1, "hints applied by default");
        assert!(matches!(&changes[0], Change::Library { reason, .. } if reason == "import"));
        let (r, _) = call(
            &mut engine,
            7,
            "get_project",
            json!({ "project_id": format!("{}:Cable Clip", root.id) }),
        );
        assert_eq!(structured(&r)["creator"], "PrintTools");
        let (r, _) = call(&mut engine, 8, "list_inbox", json!({ "root_id": root.id }));
        assert_eq!(structured(&r)["files"][0]["name"], "hook.stl");
        let (r, _) = call(
            &mut engine,
            9,
            "promote_inbox",
            json!({ "root_id": root.id, "items": [{ "file": "hook.stl", "name": "Hook" }] }),
        );
        assert_eq!(structured(&r)["created"][0]["rel_path"], "Hook");
        let (r, _) = call(
            &mut engine,
            10,
            "rename_project",
            json!({ "project_id": format!("{}:Hook", root.id), "new_name": "Wall Hook" }),
        );
        assert_eq!(structured(&r)["rel_path"], "Wall Hook");
        let (r, _) = call(
            &mut engine,
            11,
            "move_projects",
            json!({ "project_ids": [format!("{}:Wall Hook", root.id)], "dest_root": root.id, "dest_rel": "Hooks" }),
        );
        assert_eq!(structured(&r)["moved"][0]["rel_path"], "Hooks/Wall Hook");
        assert!(lib.path().join("Hooks/Wall Hook/hook.stl").is_file());
    }

    #[test]
    fn shared_import_frees_the_engine_while_files_move() {
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        touch(&downloads.path().join("Cable Clip/clip.stl"), 10);
        std::fs::write(downloads.path().join("Cable Clip/README.md"), b"by PrintTools\nCC0\n").unwrap();
        touch(&downloads.path().join("hook.stl"), 10);
        let mut engine = Engine::open(data.path()).unwrap();
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        let shared = SharedEngine::new(engine);
        let msg = |id: u64, name: &str, args: Value| json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": args } });
        let items = json!([{ "source": downloads.path().join("Cable Clip"), "action": "project", "name": "Cable Clip" }, { "source": downloads.path().join("hook.stl"), "action": "inbox" }]);
        // writes off: the shared path keeps the gate
        fn window<'a>(show: &'a mut dyn FnMut(ImportProgress)) -> Session<'a> {
            Session {
                import_progress: Some(show),
                ..Default::default()
            }
        }
        let mut none = |_: ImportProgress| {};
        let out = handle_shared(
            &shared,
            &msg(1, "execute_import", json!({ "root_id": root.id, "items": items })),
            &mut window(&mut none),
        );
        assert_eq!(out.response.unwrap()["result"]["isError"], true);
        assert!(out.changes.is_empty());
        shared
            .lock()
            .unwrap()
            .set_mcp_settings(McpSettings {
                enabled: true,
                allow_writes: true,
                import_dirs: vec![downloads.path().to_path_buf()],
                ..Default::default()
            })
            .unwrap();
        // every other message takes the lock and goes the usual way
        let out = handle_shared(
            &shared,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
            &mut window(&mut none),
        );
        assert_eq!(out.response.unwrap()["result"], json!({}));
        // during the copy phase the engine is free; during metadata it is held (by us)
        let mut free_during_copy = Vec::new();
        let mut phases = Vec::new();
        let mut probe = |p: ImportProgress| {
            if p.phase == "copy" {
                free_during_copy.push(shared.try_lock().is_some());
            }
            phases.push(p.phase);
        };
        // the client that asked with a progress token hears about it too (#102)
        let mut notes: Vec<Value> = Vec::new();
        let mut sink = |v: Value| notes.push(v);
        let mut asking = msg(3, "execute_import", json!({ "root_id": root.id, "items": items }));
        asking["params"]["_meta"] = json!({ "progressToken": "imp" });
        let out = handle_shared(
            &shared,
            &asking,
            &mut Session {
                notify: Some(&mut sink),
                import_progress: Some(&mut probe),
                ..Default::default()
            },
        );
        assert_eq!(notes[0]["params"]["progressToken"], "imp");
        assert_eq!(notes[0]["params"]["message"], "Importing Cable Clip (1 of 2)");
        assert_eq!(notes[0]["params"]["total"], 4.0);
        assert!(
            !free_during_copy.is_empty() && free_during_copy.iter().all(|f| *f),
            "{free_during_copy:?}"
        );
        assert!(phases.contains(&"metadata".to_string()), "{phases:?}");
        let r = out.response.unwrap();
        let v = &r["result"]["structuredContent"];
        assert_eq!(v["projects"], json!(["Cable Clip"]), "{r}");
        assert_eq!(v["inbox_files"], 1);
        assert_eq!(v["metadata_written"], 1);
        assert!(matches!(&out.changes[0], Change::Library { reason, .. } if reason == "import"));
        assert_eq!(
            shared
                .lock()
                .unwrap()
                .get_project(&format!("{}:Cable Clip", root.id))
                .unwrap()
                .creator
                .as_deref(),
            Some("PrintTools")
        );
        // the import is in the journal of what agents changed, the refused one is not (#103)
        let journal = shared.lock().unwrap().mcp_audit(10, 0).unwrap();
        assert_eq!(journal.total, 1);
        assert_eq!(journal.entries[0].tool, "execute_import");
        assert_eq!(journal.entries[0].projects[0].title, "Cable Clip");
        // a bad request fails the same way as through `handle`
        let out = handle_shared(
            &shared,
            &msg(4, "execute_import", json!({ "root_id": root.id, "items": [] })),
            &mut window(&mut none),
        );
        assert_eq!(out.response.unwrap()["result"]["isError"], true);
        assert!(shared.try_lock().is_some(), "the lock is released on failure");
    }
}
