//! Commands are thin wrappers over the engine. Synchronous ones carry
//! `#[tauri::command(async)]`: Tauri runs a plain `fn` command on the main thread, and the
//! main thread is the window. Waiting for the engine lock there, while a scan or an import
//! holds it, froze the whole window (not just the one request); on the runtime's thread
//! pool the request waits and the window keeps painting. Long jobs still go through
//! `spawn_blocking` so they also stay clear of the async workers.
use crate::state::{self, AppState};
use meshkeep_engine::ai::{AiSettings, AiTestReport, MetadataSuggestion, SharedProvider};
use meshkeep_engine::collections::{Collection, SmartCollection};
use meshkeep_engine::conventions::{CheckReport, Conventions};
use meshkeep_engine::diagnostics::{self, DiagnosticsReport};
use meshkeep_engine::enrich::{self, EnrichReport, PageSuggestion};
use meshkeep_engine::hints::Hints;
use meshkeep_engine::import::{ImportItem, ImportReport, ImportRequest, InboxFile};
use meshkeep_engine::model::{
    Facets, FileThumb, FolderNode, LibraryRoot, ListQuery, Project, ProjectSummary, ScanReport, SyncMode, TagCount, ThumbJob,
    ThumbLocation, ThumbStats,
};
use meshkeep_engine::settings::{McpSettings, NetworkSettings};
use meshkeep_engine::threemf::{self, EmbeddedPicture};
use meshkeep_engine::{
    BatchReport, BatchUpdate, CreatorSuggestions, DuplicateReport, EngineError, MoveReport, PackProgress, PackReport, PromoteItem,
    PromoteReport, UpdateMetadata,
};
use serde::Serialize;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tauri::ipc::{InvokeBody, Request, Response};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

/// Error shape the frontend can switch on.
#[derive(Debug, Serialize)]
pub struct AppError {
    pub code: &'static str,
    pub message: String,
}

impl From<EngineError> for AppError {
    fn from(e: EngineError) -> Self {
        let code = match &e {
            EngineError::SidecarConflict => "sidecar_conflict",
            EngineError::SidecarInvalid(_) => "sidecar_invalid",
            EngineError::RootOffline(_) => "root_offline",
            EngineError::RootNotFound(_) | EngineError::ProjectNotFound(_) => "not_found",
            EngineError::RootExists(_) => "root_exists",
            EngineError::NotADirectory(_) => "not_a_directory",
            EngineError::Pattern(_) => "invalid_pattern",
            EngineError::Io { .. } => "io",
            EngineError::Index(_) => "index",
            EngineError::Serde(_) => "serde",
            EngineError::Watch(_) => "watch",
            EngineError::InvalidName(_) => "invalid_name",
            EngineError::AlreadyExists(_) => "already_exists",
            EngineError::NotAllowed(_) => "not_allowed",
            EngineError::AiDisabled => "ai_disabled",
            EngineError::AiUnauthorized(_) => "ai_unauthorized",
            EngineError::AiRateLimited(_) => "ai_rate_limited",
            EngineError::AiInvalidResponse(_) => "ai_invalid_response",
            EngineError::AiUnavailable(_) => "ai_unavailable",
            EngineError::PageFetchDisabled => "page_fetch_disabled",
            EngineError::PageFetch(_) => "page_fetch",
            EngineError::ConventionsInvalid(_) => "conventions_invalid",
        };
        // The UI translates these codes with its own prefix ("The AI answer could not be
        // used: …"), so the message carries the detail only; the Display string would repeat
        // the prefix in English.
        let message = match e {
            EngineError::AiUnauthorized(detail)
            | EngineError::AiRateLimited(detail)
            | EngineError::AiInvalidResponse(detail)
            | EngineError::AiUnavailable(detail)
            | EngineError::PageFetch(detail) => detail,
            other => other.to_string(),
        };
        AppError { code, message }
    }
}
impl From<tauri::Error> for AppError {
    fn from(e: tauri::Error) -> Self {
        AppError {
            code: "shell",
            message: e.to_string(),
        }
    }
}
impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError {
            code: "io",
            message: e.to_string(),
        }
    }
}
type CmdResult<T> = Result<T, AppError>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    version: String,
    data_dir: String,
    test_mode: bool,
    e2e_build: bool,
    /// Built with the self-updater (private NSIS builds).
    updater: bool,
    /// Built for the Microsoft Store (updates come from the Store).
    store: bool,
    /// Update channel of this build ("dev", "stable") or `None` without an updater.
    channel: Option<String>,
    os: String,
    arch: String,
    webview: String,
    /// "Windows 10.0.26100" style string for bug reports.
    os_version: String,
    /// What the engine had to repair to start (a store file set aside, the index made
    /// again); the window says it once (#135). Empty on a normal start.
    startup_notices: Vec<meshkeep_engine::StartupNotice>,
}

#[tauri::command(async)]
pub fn app_info(app: AppHandle, state: State<AppState>) -> AppInfo {
    // the window asks for this when it comes up and shows the notices: from here on they
    // count as said (`startup_notices_told`), for this session they stay in the answer
    let startup_notices = {
        let engine = state.engine.lock().unwrap();
        engine.startup_notices_told();
        engine.startup_notices().to_vec()
    };
    AppInfo {
        version: app.package_info().version.to_string(),
        data_dir: state.data_dir.to_string_lossy().into_owned(),
        test_mode: state.config.test_mode,
        e2e_build: cfg!(feature = "e2e"),
        updater: cfg!(feature = "updater"),
        store: cfg!(feature = "store"),
        channel: if cfg!(feature = "updater") {
            app.config()
                .plugins
                .0
                .get("meshkeep")
                .and_then(|v| v.get("channel"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        } else {
            None
        },
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        webview: tauri::webview_version().unwrap_or_else(|_| "unknown".into()),
        os_version: os_info::get().to_string(),
        startup_notices,
    }
}

/// Last `lines` lines of the app log for a bug report, with the home directory shortened to
/// `~` so a pasted excerpt does not carry the user name (APP-12).
#[tauri::command(async)]
pub fn log_tail(app: AppHandle, lines: usize) -> CmdResult<String> {
    let path = app
        .path()
        .app_log_dir()
        .map_err(|e| AppError {
            code: "io",
            message: e.to_string(),
        })?
        .join("meshkeep.log");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(AppError {
                code: "io",
                message: format!("{}: {e}", path.display()),
            })
        }
    };
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(lines.clamp(1, 2000));
    let tail = all[start..].join("\n");
    Ok(diagnostics::redact(&tail, app.path().home_dir().ok().as_deref()))
}

/// Where the folder picker of a diagnostics export is answered without a dialog in test mode:
/// `MESHKEEP_PICK_SAVE_DIR` first, else the general `MESHKEEP_PICK_FOLDER`.
fn test_mode_folder(app: &AppHandle, vars: &[&str]) -> Option<PathBuf> {
    if !app.state::<AppState>().config.test_mode {
        return None;
    }
    vars.iter().find_map(|v| std::env::var_os(v).map(PathBuf::from))
}

/// APP-8: writes the diagnostics package (log files, settings without secrets, roots,
/// environment) as a zip into a folder the user picks and reveals it. `None` when the picker
/// was cancelled. Nothing leaves the machine; the user attaches the file to a report.
#[tauri::command]
pub async fn export_diagnostics(app: AppHandle) -> CmdResult<Option<DiagnosticsReport>> {
    let folder = match test_mode_folder(&app, &["MESHKEEP_PICK_SAVE_DIR", "MESHKEEP_PICK_FOLDER"]) {
        Some(p) => Some(p),
        None => {
            let picker = app.clone();
            tauri::async_runtime::spawn_blocking(move || picker.dialog().file().blocking_pick_folder())
                .await
                .map_err(|e| AppError {
                    code: "shell",
                    message: e.to_string(),
                })?
                .map(|p| PathBuf::from(p.to_string()))
        }
    };
    let Some(folder) = folder else { return Ok(None) };
    let handle = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || -> CmdResult<DiagnosticsReport> {
        let state = handle.state::<AppState>();
        let environment = environment_block(&handle, &state);
        let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
        let out = folder.join(diagnostics::file_name(now));
        let sources = diagnostics::Sources {
            log_dir: handle.path().app_log_dir().ok(),
            data_dir: state.data_dir.clone(),
            environment,
            home: handle.path().home_dir().ok(),
        };
        Ok(diagnostics::write_package(&out, &sources)?)
    })
    .await
    .map_err(|e| AppError {
        code: "shell",
        message: e.to_string(),
    })??;
    log::info!(
        "diagnostics package written: {} entries, {} bytes",
        report.entries.len(),
        report.bytes
    );
    if !app.state::<AppState>().config.test_mode {
        let _ = app.opener().reveal_item_in_dir(&report.path);
    }
    Ok(Some(report))
}

/// `environment.txt` of the package: what the About card shows plus the library's shape
/// and the state of the opt-in features. Paths are shortened by the engine when written.
fn environment_block(app: &AppHandle, state: &AppState) -> String {
    let info = app_info(app.clone(), app.state::<AppState>());
    let mut engine = state.engine.lock().unwrap();
    let roots: Vec<serde_json::Value> = engine
        .roots()
        .unwrap_or_default()
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id, "path": r.path, "mode": r.mode, "status": r.status,
                "last_scan": r.last_scan, "last_error": r.last_error, "last_error_kind": r.last_error_kind,
            })
        })
        .collect();
    let (projects, total_bytes) = engine.count(None).unwrap_or_default();
    let mcp = engine.mcp_settings();
    let details = serde_json::json!({
        "exported_at": time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339).unwrap_or_default(),
        "app": { "version": info.version, "channel": info.channel, "updater": info.updater, "store": info.store, "e2e_build": info.e2e_build, "test_mode": info.test_mode },
        "system": { "os": info.os_version, "arch": info.arch, "webview": info.webview },
        "data_dir": info.data_dir,
        "startup_notices": info.startup_notices,
        "library": { "projects": projects, "total_bytes": total_bytes, "favorites": engine.favorite_count().unwrap_or(0), "roots": roots },
        "previews": { "location": engine.thumb_location(), "stats": engine.thumb_stats().ok() },
        "scanner": { "ignore": engine.ignore_patterns(), "container_dirs": engine.container_dirs() },
        "network": engine.network_settings(),
        "ai": { "provider": engine.ai_settings().provider, "model": engine.ai_settings().model, "key_stored": state.ai_keys.get(engine.ai_settings().provider).ok().flatten().is_some() },
        "mcp": { "enabled": mcp.enabled, "allow_writes": mcp.allow_writes, "port": mcp.port, "import_dirs": mcp.import_dirs, "status": state.mcp.status(mcp.port) },
    });
    format!(
        "Meshkeep {} diagnostics\n\n{}\n",
        info.version,
        serde_json::to_string_pretty(&details).unwrap_or_default()
    )
}

/// Opens the folder with `meshkeep.log` in the file manager.
#[tauri::command(async)]
pub fn open_log_dir(app: AppHandle) -> CmdResult<()> {
    let dir = app.path().app_log_dir()?;
    std::fs::create_dir_all(&dir)?;
    app.opener()
        .open_path(dir.to_string_lossy().into_owned(), None::<&str>)
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })
}

/// Opens a web link in the default browser; only http(s), so a crafted sidecar cannot launch
/// anything else through this command.
#[tauri::command(async)]
pub fn open_url(app: AppHandle, url: String) -> CmdResult<()> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(AppError {
            code: "not_allowed",
            message: format!("not a web link: {url}"),
        });
    }
    app.opener().open_url(url, None::<&str>).map_err(|e| AppError {
        code: "shell",
        message: e.to_string(),
    })
}

#[tauri::command(async)]
pub fn get_roots(state: State<AppState>) -> CmdResult<Vec<LibraryRoot>> {
    Ok(state.engine.lock().unwrap().roots()?)
}

#[tauri::command(async)]
pub fn add_root(app: AppHandle, state: State<AppState>, path: String, mode: Option<SyncMode>) -> CmdResult<LibraryRoot> {
    let mode = mode.unwrap_or(SyncMode::Watch);
    let root = { state.engine.lock().unwrap().add_root(&PathBuf::from(path), mode)? };
    if mode == SyncMode::Watch {
        state::start_watcher_for(&app, &root.id);
    }
    Ok(root)
}

#[tauri::command(async)]
pub fn remove_root(app: AppHandle, id: String) -> CmdResult<LibraryRoot> {
    let root = state::change_root(&app, &id, |engine| engine.remove_root(&id))?;
    let _ = app.emit("library://changed", serde_json::json!({ "rootId": id, "reason": "root_removed" }));
    Ok(root)
}

#[tauri::command(async)]
pub fn set_root_mode(
    app: AppHandle,
    state: State<AppState>,
    id: String,
    mode: SyncMode,
    poll_interval_secs: Option<u64>,
) -> CmdResult<LibraryRoot> {
    let before = { state.engine.lock().unwrap().root(&id)?.mode };
    // Watch stays watch (the call changes something else, like the poll interval): a watcher
    // that runs is left alone. Replacing it would lose what happens between the old one and
    // the new one, with no catch-up to make up for it. One that is not running (it could not
    // start, or the folder was gone) gets another try, and then a catch-up.
    if before == SyncMode::Watch && mode == SyncMode::Watch {
        let root = { state.engine.lock().unwrap().set_root_mode(&id, mode, poll_interval_secs)? };
        if !state::is_watching(&app, &id) {
            let start = state::start_watcher_for(&app, &id);
            if matches!(start, state::WatchStart::Started | state::WatchStart::Failed) {
                state::catch_up(&app, &id);
            }
        }
        return Ok(root);
    }
    let root = state::change_root(&app, &id, |engine| engine.set_root_mode(&id, mode, poll_interval_secs))?;
    if mode == SyncMode::Watch {
        let start = state::start_watcher_for(&app, &id);
        // the new watcher knows nothing of what changed while the root was manual or polled
        if matches!(start, state::WatchStart::Started | state::WatchStart::Failed) {
            state::catch_up(&app, &id);
        }
    }
    Ok(root)
}

/// Long-running: runs on a blocking thread, streams `scan://progress`, ends with `library://changed`.
#[tauri::command]
pub async fn scan_root(app: AppHandle, id: String) -> CmdResult<ScanReport> {
    let handle = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<AppState>();
        let mut engine = state.engine.lock().unwrap();
        let mut last = Instant::now() - Duration::from_secs(1);
        engine.scan_root(&id, |p| {
            if last.elapsed() >= Duration::from_millis(100) {
                last = Instant::now();
                let _ = handle.emit("scan://progress", &p);
            }
        })
    })
    .await
    .map_err(|e| AppError {
        code: "shell",
        message: e.to_string(),
    })??;
    let _ = app.emit(
        "library://changed",
        serde_json::json!({ "rootId": report.root_id, "report": report, "reason": "scan" }),
    );
    Ok(report)
}

#[tauri::command(async)]
pub fn list_projects(state: State<AppState>, query: ListQuery) -> CmdResult<Vec<ProjectSummary>> {
    Ok(state.engine.lock().unwrap().list_projects(&query)?)
}

/// The project as the index has it. If its folder is gone from an online root, the library
/// was changed outside the app: the root is read again in the background and the window
/// refreshes when that is done (`state::repair_root`).
#[tauri::command(async)]
pub fn get_project(app: AppHandle, state: State<AppState>, id: String) -> CmdResult<Project> {
    let (project, stale) = {
        let engine = state.engine.lock().unwrap();
        (engine.get_project(&id)?, engine.stale_root(&id, None))
    };
    if let Some(root_id) = stale {
        state::repair_root(&app, &root_id, &id, state::Missing::Folder);
    }
    Ok(project)
}

/// The project read anew from its folder, index included: what "Reload" after a save
/// conflict asks for. `get_project` answers from the index, which may not have seen the
/// other program's change yet (`Engine::reload_project`).
#[tauri::command(async)]
pub fn reload_project(app: AppHandle, state: State<AppState>, id: String) -> CmdResult<Project> {
    let project = { state.engine.lock().unwrap().reload_project(&id)? };
    let _ = app.emit("project://changed", serde_json::json!({ "projectId": project.id }));
    Ok(project)
}

#[tauri::command(async)]
pub fn tag_counts(state: State<AppState>, root_id: Option<String>) -> CmdResult<Vec<TagCount>> {
    Ok(state.engine.lock().unwrap().tag_counts(root_id.as_deref())?)
}

#[tauri::command(async)]
pub fn facets(state: State<AppState>, root_id: Option<String>) -> CmdResult<Facets> {
    Ok(state.engine.lock().unwrap().facets(root_id.as_deref())?)
}

#[tauri::command(async)]
pub fn folder_tree(state: State<AppState>, root_id: String) -> CmdResult<Vec<FolderNode>> {
    Ok(state.engine.lock().unwrap().folder_tree(&root_id)?)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryStats {
    projects: u32,
    total_bytes: u64,
    favorites: u32,
}

#[tauri::command(async)]
pub fn library_stats(state: State<AppState>, root_id: Option<String>) -> CmdResult<LibraryStats> {
    let engine = state.engine.lock().unwrap();
    let (projects, total_bytes) = engine.count(root_id.as_deref())?;
    let favorites = engine.favorite_count()?;
    Ok(LibraryStats {
        projects,
        total_bytes,
        favorites,
    })
}

/// Raw bytes of a file inside a project (models for the viewer, images). No JSON, no base64.
#[tauri::command]
pub async fn read_project_file(app: AppHandle, project_id: String, rel_path: String) -> CmdResult<Response> {
    // on disk or inside the project's packed archive (LIB-9); read outside the engine lock
    let located = {
        let state = app.state::<AppState>();
        let engine = state.engine.lock().unwrap();
        let located = engine.locate(&project_id, &rel_path);
        located.map_err(|e| (e, engine.stale_root(&project_id, Some(&rel_path))))
    };
    let located = match located {
        Ok(l) => l,
        Err((e, stale)) => {
            // an indexed file that is gone: the library changed outside the app
            if let Some(root_id) = stale {
                state::repair_root(&app, &root_id, &project_id, state::Missing::File(rel_path));
            }
            return Err(e.into());
        }
    };
    let packed = matches!(located, meshkeep_engine::packed::Located::Packed { .. });
    let read = tauri::async_runtime::spawn_blocking(move || located.read())
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })?;
    let bytes = match read {
        Ok(bytes) => bytes,
        Err(e) => {
            // Gone between the look-up and the read, or an entry that is no longer in a
            // packed project's archive (the archive is there, so the look-up succeeded).
            if matches!(&e, EngineError::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound) {
                let state = app.state::<AppState>();
                let (root, missing) = {
                    let engine = state.engine.lock().unwrap();
                    if packed {
                        (engine.online_root_of(&project_id), state::Missing::Entry(rel_path))
                    } else {
                        let root = engine.stale_root(&project_id, Some(&rel_path));
                        (root, state::Missing::File(rel_path))
                    }
                };
                if let Some(root_id) = root {
                    state::repair_root(&app, &root_id, &project_id, missing);
                }
            }
            return Err(e.into());
        }
    };
    Ok(Response::new(bytes))
}

/// Photos stored inside the project's 3MF files (MakerWorld downloads), for the gallery.
#[tauri::command]
pub async fn embedded_pictures(app: AppHandle, project_id: String) -> CmdResult<Vec<EmbeddedPicture>> {
    let files = { app.state::<AppState>().engine.lock().unwrap().threemf_files(&project_id)? };
    tauri::async_runtime::spawn_blocking(move || threemf::pictures_of(&files))
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })
}

/// Raw bytes of one of those photos, read straight from the archive.
#[tauri::command]
pub async fn read_embedded_picture(app: AppHandle, project_id: String, rel_path: String, entry: String) -> CmdResult<Response> {
    let path = {
        app.state::<AppState>()
            .engine
            .lock()
            .unwrap()
            .resolve_file(&project_id, &rel_path)?
    };
    let bytes = tauri::async_runtime::spawn_blocking(move || threemf::read_picture(&path, &entry))
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })??;
    Ok(Response::new(bytes))
}

#[tauri::command(async)]
pub fn update_metadata(app: AppHandle, state: State<AppState>, project_id: String, update: UpdateMetadata) -> CmdResult<Project> {
    let project = { state.engine.lock().unwrap().update_metadata(&project_id, update)? };
    let _ = app.emit("project://changed", serde_json::json!({ "projectId": project.id }));
    Ok(project)
}

/// META-6: one change for a multi-selection, written by the engine project by project.
#[tauri::command(async)]
pub fn batch_update_metadata(
    app: AppHandle,
    state: State<AppState>,
    project_ids: Vec<String>,
    update: BatchUpdate,
) -> CmdResult<BatchReport> {
    let report = { state.engine.lock().unwrap().batch_update_metadata(&project_ids, &update)? };
    for id in &project_ids {
        let _ = app.emit("project://changed", serde_json::json!({ "projectId": id }));
    }
    Ok(report)
}

/// Opens a folder of a root (tree node, inbox) in the file manager.
#[tauri::command(async)]
pub fn reveal_folder(app: AppHandle, state: State<AppState>, root_id: String, rel_path: String) -> CmdResult<()> {
    let dir = { state.engine.lock().unwrap().resolve_dir(&root_id, &rel_path)? };
    app.opener()
        .open_path(dir.to_string_lossy().into_owned(), None::<&str>)
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })
}

#[tauri::command(async)]
pub fn reveal_project(app: AppHandle, state: State<AppState>, project_id: String) -> CmdResult<()> {
    let dir = {
        let engine = state.engine.lock().unwrap();
        let p = engine.get_project(&project_id)?;
        engine.project_dir(&p)?
    };
    app.opener().reveal_item_in_dir(dir).map_err(|e| AppError {
        code: "shell",
        message: e.to_string(),
    })
}

/// Opens a project file with the system's default app. A file inside a packed archive is
/// copied to the app's cache first (LIB-9), so a slicer can open it without unpacking.
#[tauri::command]
pub async fn open_project_file(app: AppHandle, project_id: String, rel_path: String) -> CmdResult<()> {
    let (located, cache) = {
        let state = app.state::<AppState>();
        let engine = state.engine.lock().unwrap();
        (engine.locate(&project_id, &rel_path)?, engine.opened_cache_dir())
    };
    let path = tauri::async_runtime::spawn_blocking(move || located.materialize(&cache))
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })??;
    app.opener()
        .open_path(path.to_string_lossy().into_owned(), None::<&str>)
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })
}

/// Native multi-file picker for imports (archives, models, folders are dropped instead).
/// In test mode `MESHKEEP_PICK_FILES` (`;`-separated paths) short-circuits the dialog.
#[tauri::command]
pub async fn pick_import_files(app: AppHandle) -> CmdResult<Vec<String>> {
    if app.state::<AppState>().config.test_mode {
        if let Some(p) = std::env::var_os("MESHKEEP_PICK_FILES") {
            return Ok(p
                .to_string_lossy()
                .split(';')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string())
                .collect());
        }
    }
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .add_filter("Archives and models", &["zip", "stl", "obj", "3mf", "step", "stp", "ply", "amf"])
            .blocking_pick_files()
    })
    .await
    .map_err(|e| AppError {
        code: "shell",
        message: e.to_string(),
    })?;
    Ok(picked.unwrap_or_default().into_iter().map(|p| p.to_string()).collect())
}

/// Native folder picker. In test mode `MESHKEEP_PICK_FOLDER` short-circuits the dialog
/// (a narrow test seam, see docs/spec/04-quality.md).
#[tauri::command]
pub async fn pick_folder(app: AppHandle) -> CmdResult<Option<String>> {
    if app.state::<AppState>().config.test_mode {
        if let Some(p) = std::env::var_os("MESHKEEP_PICK_FOLDER") {
            return Ok(Some(p.to_string_lossy().into_owned()));
        }
    }
    let picked = tauri::async_runtime::spawn_blocking(move || app.dialog().file().blocking_pick_folder())
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })?;
    Ok(picked.map(|p| p.to_string()))
}

#[tauri::command(async)]
pub fn get_ignore_patterns(state: State<AppState>) -> Vec<String> {
    state.engine.lock().unwrap().ignore_patterns().to_vec()
}

#[tauri::command(async)]
pub fn set_ignore_patterns(state: State<AppState>, patterns: Vec<String>) -> CmdResult<Vec<String>> {
    let mut engine = state.engine.lock().unwrap();
    engine.set_ignore_patterns(patterns)?;
    Ok(engine.ignore_patterns().to_vec())
}

#[tauri::command(async)]
pub fn get_container_dirs(state: State<AppState>) -> Vec<String> {
    state.engine.lock().unwrap().container_dirs().to_vec()
}

#[tauri::command(async)]
pub fn set_container_dirs(state: State<AppState>, names: Vec<String>) -> CmdResult<Vec<String>> {
    let mut engine = state.engine.lock().unwrap();
    engine.set_container_dirs(names)?;
    Ok(engine.container_dirs().to_vec())
}

#[tauri::command(async)]
pub fn get_thumb_location(state: State<AppState>) -> ThumbLocation {
    state.engine.lock().unwrap().thumb_location()
}

#[tauri::command(async)]
pub fn set_thumb_location(state: State<AppState>, location: ThumbLocation) -> CmdResult<ThumbLocation> {
    Ok(state.engine.lock().unwrap().set_thumb_location(location)?)
}

// ---- favorites, rename, delete ---------------------------------------------------------

#[tauri::command(async)]
pub fn set_favorite(app: AppHandle, state: State<AppState>, project_id: String, favorite: bool) -> CmdResult<Project> {
    let project = { state.engine.lock().unwrap().set_favorite(&project_id, favorite)? };
    let _ = app.emit("project://changed", serde_json::json!({ "projectId": project.id }));
    Ok(project)
}

#[tauri::command]
pub async fn fetch_model_page(app: AppHandle, project_id: String) -> CmdResult<PageSuggestion> {
    let handle = app.clone();
    let out = tauri::async_runtime::spawn_blocking(move || handle.state::<AppState>().engine.lock().unwrap().fetch_model_page(&project_id))
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })??;
    Ok(out)
}

#[tauri::command]
pub async fn fetch_model_pages(app: AppHandle, project_ids: Vec<String>) -> CmdResult<EnrichReport> {
    let handle = app.clone();
    let out = tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<AppState>();
        let mut engine = state.engine.lock().unwrap();
        engine.fetch_model_pages(&project_ids, |p| {
            let _ = handle.emit("enrich://progress", &p);
        })
    })
    .await
    .map_err(|e| AppError {
        code: "shell",
        message: e.to_string(),
    })??;
    Ok(out)
}

#[tauri::command(async)]
pub fn project_hints(state: State<AppState>, project_id: String) -> CmdResult<Hints> {
    Ok(state.engine.lock().unwrap().project_hints(&project_id)?)
}

#[tauri::command]
pub async fn creator_suggestions(app: AppHandle) -> CmdResult<CreatorSuggestions> {
    let handle = app.clone();
    let out = tauri::async_runtime::spawn_blocking(move || handle.state::<AppState>().engine.lock().unwrap().creator_suggestions())
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })??;
    Ok(out)
}

#[tauri::command(async)]
pub fn dismiss_creator_hint(state: State<AppState>, project_id: String, value: String) -> CmdResult<()> {
    Ok(state.engine.lock().unwrap().dismiss_creator_hint(&project_id, &value)?)
}

#[tauri::command]
pub async fn find_duplicates(app: AppHandle) -> CmdResult<DuplicateReport> {
    let handle = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<AppState>();
        let mut engine = state.engine.lock().unwrap();
        let mut last = Instant::now() - Duration::from_secs(1);
        engine.find_duplicates(|p| {
            if p.done == p.total || last.elapsed() >= Duration::from_millis(100) {
                last = Instant::now();
                let _ = handle.emit("duplicates://progress", &p);
            }
        })
    })
    .await
    .map_err(|e| AppError {
        code: "shell",
        message: e.to_string(),
    })??;
    Ok(report)
}

#[tauri::command(async)]
pub fn move_projects(
    app: AppHandle,
    state: State<AppState>,
    project_ids: Vec<String>,
    root_id: String,
    dest_rel: String,
) -> CmdResult<MoveReport> {
    let report = { state.engine.lock().unwrap().move_projects(&project_ids, &root_id, &dest_rel)? };
    if !report.moved.is_empty() {
        let old_ids: Vec<&String> = project_ids
            .iter()
            .filter(|id| report.failed.iter().all(|f| &f.project_id != *id))
            .collect();
        let _ = app.emit(
            "library://changed",
            serde_json::json!({ "rootId": root_id, "report": serde_json::Value::Null, "reason": "move", "oldIds": old_ids }),
        );
    }
    Ok(report)
}

#[tauri::command(async)]
pub fn rename_project(app: AppHandle, state: State<AppState>, project_id: String, new_name: String) -> CmdResult<Project> {
    let project = { state.engine.lock().unwrap().rename_project(&project_id, &new_name)? };
    let _ = app.emit(
        "library://changed",
        serde_json::json!({ "rootId": project.root_id, "report": serde_json::Value::Null, "reason": "rename", "oldId": project_id, "newId": project.id }),
    );
    Ok(project)
}

/// Moves the project directory to the OS trash (IMP-5).
#[tauri::command(async)]
pub fn delete_project(app: AppHandle, state: State<AppState>, project_id: String) -> CmdResult<()> {
    let root_id = {
        let mut engine = state.engine.lock().unwrap();
        let p = engine.get_project(&project_id)?;
        engine.delete_project(&project_id)?;
        p.root_id
    };
    let _ = app.emit(
        "library://changed",
        serde_json::json!({ "rootId": root_id, "report": serde_json::Value::Null, "reason": "delete", "oldId": project_id }),
    );
    Ok(())
}

/// Moves one file to the OS trash. `None` when the project vanished with it.
#[tauri::command(async)]
pub fn delete_file(app: AppHandle, state: State<AppState>, project_id: String, rel_path: String) -> CmdResult<Option<Project>> {
    let (root_id, project) = {
        let mut engine = state.engine.lock().unwrap();
        let p = engine.get_project(&project_id)?;
        (p.root_id, engine.delete_file(&project_id, &rel_path)?)
    };
    match &project {
        Some(p) => {
            let _ = app.emit("project://changed", serde_json::json!({ "projectId": p.id }));
        }
        None => {
            let _ = app.emit(
                "library://changed",
                serde_json::json!({ "rootId": root_id, "report": serde_json::Value::Null, "reason": "delete", "oldId": project_id }),
            );
        }
    }
    Ok(project)
}

// ---- thumbnails ----------------------------------------------------------------------

#[tauri::command(async)]
pub fn thumb_queue(state: State<AppState>, limit: Option<u32>) -> CmdResult<Vec<ThumbJob>> {
    Ok(state.engine.lock().unwrap().thumb_queue(limit.unwrap_or(50))?)
}

#[tauri::command(async)]
pub fn thumb_stats(state: State<AppState>) -> CmdResult<ThumbStats> {
    Ok(state.engine.lock().unwrap().thumb_stats()?)
}

/// Raw PNG bytes in the request body; the job the picture was made for (as `thumb_queue`
/// handed it out) travels as URL-encoded JSON in a header (headers must be ASCII, folder
/// names need not be). `None` when the source file has changed since the job was handed out:
/// nothing is stored then, and the project is still in the queue (#124).
#[tauri::command(async)]
pub fn store_thumbnail(state: State<AppState>, request: Request<'_>) -> CmdResult<Option<String>> {
    let job: ThumbJob = request
        .headers()
        .get("x-thumb-job")
        .and_then(|v| v.to_str().ok())
        .map(percent_decode)
        .and_then(|json| serde_json::from_str(&json).ok())
        .ok_or(AppError {
            code: "shell",
            message: "missing or unreadable x-thumb-job header".into(),
        })?;
    let InvokeBody::Raw(png) = request.body() else {
        return Err(AppError {
            code: "shell",
            message: "thumbnail body must be raw bytes".into(),
        });
    };
    Ok(state.engine.lock().unwrap().store_thumbnail_of(&job, png)?)
}

#[tauri::command(async)]
pub fn store_embedded_thumbnail(state: State<AppState>, project_id: String) -> CmdResult<String> {
    Ok(state.engine.lock().unwrap().store_embedded_thumbnail(&project_id)?)
}

#[tauri::command(async)]
pub fn thumbnail_failed(state: State<AppState>, job: ThumbJob, reason: String) -> CmdResult<bool> {
    Ok(state.engine.lock().unwrap().thumbnail_failed_of(&job, &reason)?)
}

/// VIEW-8: the cached previews of a project's model files.
#[tauri::command(async)]
pub fn file_thumbs(state: State<AppState>, project_id: String) -> CmdResult<Vec<FileThumb>> {
    Ok(state.engine.lock().unwrap().file_thumbs(&project_id)?)
}

/// Raw PNG bytes of one model file's preview; project id and file path travel URL-encoded
/// in headers (as in `store_thumbnail`).
#[tauri::command(async)]
pub fn store_file_thumbnail(state: State<AppState>, request: Request<'_>) -> CmdResult<String> {
    let header = |name: &'static str| {
        request
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(percent_decode)
            .ok_or(AppError {
                code: "shell",
                message: format!("missing {name} header"),
            })
    };
    let project_id = header("x-project-id")?;
    let rel_path = header("x-rel-path")?;
    let InvokeBody::Raw(png) = request.body() else {
        return Err(AppError {
            code: "shell",
            message: "thumbnail body must be raw bytes".into(),
        });
    };
    Ok(state.engine.lock().unwrap().store_file_thumbnail(&project_id, &rel_path, png)?)
}

#[tauri::command(async)]
pub fn store_embedded_file_thumbnail(state: State<AppState>, project_id: String, rel_path: String) -> CmdResult<String> {
    Ok(state.engine.lock().unwrap().store_embedded_file_thumbnail(&project_id, &rel_path)?)
}

#[tauri::command(async)]
pub fn file_thumbnail_failed(state: State<AppState>, project_id: String, rel_path: String, reason: String) -> CmdResult<()> {
    Ok(state
        .engine
        .lock()
        .unwrap()
        .file_thumbnail_failed(&project_id, &rel_path, &reason)?)
}

#[tauri::command]
pub async fn read_thumbnail(app: AppHandle, key: String) -> CmdResult<Response> {
    let path = { app.state::<AppState>().engine.lock().unwrap().thumbnail_path(&key)? };
    let bytes = tauri::async_runtime::spawn_blocking(move || std::fs::read(path))
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })??;
    Ok(Response::new(bytes))
}

/// VIEW-4: one of the project's images becomes the preview; `None` goes back to automatic.
#[tauri::command(async)]
pub fn set_thumbnail_image(app: AppHandle, state: State<AppState>, project_id: String, rel_path: Option<String>) -> CmdResult<Project> {
    let p = state.engine.lock().unwrap().set_thumbnail_image(&project_id, rel_path.as_deref())?;
    let _ = app.emit("project://changed", serde_json::json!({ "projectId": project_id }));
    Ok(p)
}

/// VIEW-4: raw PNG bytes of the viewer's current view become the preview (header as in
/// `store_thumbnail`).
#[tauri::command(async)]
pub fn set_view_thumbnail(app: AppHandle, state: State<AppState>, request: Request<'_>) -> CmdResult<Project> {
    let project_id = request
        .headers()
        .get("x-project-id")
        .and_then(|v| v.to_str().ok())
        .map(percent_decode)
        .ok_or(AppError {
            code: "shell",
            message: "missing x-project-id header".into(),
        })?;
    let InvokeBody::Raw(png) = request.body() else {
        return Err(AppError {
            code: "shell",
            message: "thumbnail body must be raw bytes".into(),
        });
    };
    let p = state.engine.lock().unwrap().set_view_thumbnail(&project_id, png)?;
    let _ = app.emit("project://changed", serde_json::json!({ "projectId": project_id }));
    Ok(p)
}

/// Downloads the cover picture of the project's model page and makes it the preview (opt-in
/// network feature; the file is saved inside the project). The engine is held only before and
/// after the download, so the rest of the app keeps answering while it runs.
#[tauri::command]
pub async fn set_page_thumbnail(app: AppHandle, project_id: String) -> CmdResult<Project> {
    let (url, known) = { app.state::<AppState>().engine.lock().unwrap().page_cover_source(&project_id)? };
    let page_url = url.clone();
    let cover = tauri::async_runtime::spawn_blocking(move || enrich::download_cover(&page_url, known.as_deref()))
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })??;
    let p = {
        app.state::<AppState>()
            .engine
            .lock()
            .unwrap()
            .store_page_cover(&project_id, &url, cover)?
    };
    let _ = app.emit("project://changed", serde_json::json!({ "projectId": project_id }));
    Ok(p)
}

#[tauri::command(async)]
pub fn reset_thumbnail(app: AppHandle, state: State<AppState>, project_id: String) -> CmdResult<()> {
    state.engine.lock().unwrap().reset_thumbnail(&project_id)?;
    let _ = app.emit("project://changed", serde_json::json!({ "projectId": project_id }));
    Ok(())
}

#[tauri::command(async)]
pub fn clear_thumbnails(app: AppHandle, state: State<AppState>) -> CmdResult<()> {
    state.engine.lock().unwrap().clear_thumbnails()?;
    let _ = app.emit(
        "library://changed",
        serde_json::json!({ "rootId": serde_json::Value::Null, "report": serde_json::Value::Null, "reason": "thumbs_cleared" }),
    );
    Ok(())
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---- import and inbox ----------------------------------------------------------------

#[tauri::command(async)]
pub fn analyze_import(state: State<AppState>, paths: Vec<String>) -> Vec<ImportItem> {
    let paths: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
    state.engine.lock().unwrap().analyze_import(&paths)
}

/// Long-running: streams `import://progress`, ends with `library://changed` (reason "import").
#[tauri::command]
pub async fn execute_import(app: AppHandle, request: ImportRequest) -> CmdResult<ImportReport> {
    let handle = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<AppState>();
        let mut engine = state.engine.lock().unwrap();
        engine.execute_import(&request, |p| {
            let _ = handle.emit("import://progress", &p);
        })
    })
    .await
    .map_err(|e| AppError {
        code: "shell",
        message: e.to_string(),
    })??;
    let _ = app.emit(
        "library://changed",
        serde_json::json!({ "rootId": report.root_id, "report": serde_json::Value::Null, "reason": "import" }),
    );
    Ok(report)
}

/// LIB-9: pack or unpack projects. Long-running: runs on a blocking thread, streams
/// `pack://progress`, ends with `library://changed`.
#[tauri::command]
pub async fn pack_projects(app: AppHandle, project_ids: Vec<String>) -> CmdResult<PackReport> {
    run_pack(app, move |engine, progress| engine.pack_projects(&project_ids, progress)).await
}

#[tauri::command]
pub async fn unpack_projects(app: AppHandle, project_ids: Vec<String>, keep_archive: bool) -> CmdResult<PackReport> {
    run_pack(app, move |engine, progress| {
        engine.unpack_projects(&project_ids, keep_archive, progress)
    })
    .await
}

async fn run_pack(
    app: AppHandle,
    work: impl FnOnce(&mut meshkeep_engine::Engine, &mut dyn FnMut(PackProgress)) -> PackReport + Send + 'static,
) -> CmdResult<PackReport> {
    let handle = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<AppState>();
        let mut engine = state.engine.lock().unwrap();
        work(&mut engine, &mut |p| {
            let _ = handle.emit("pack://progress", &p);
        })
    })
    .await
    .map_err(|e| AppError {
        code: "shell",
        message: e.to_string(),
    })?;
    let _ = app.emit(
        "library://changed",
        serde_json::json!({ "rootId": serde_json::Value::Null, "report": serde_json::Value::Null, "reason": "pack" }),
    );
    Ok(report)
}

#[tauri::command(async)]
pub fn list_inbox(state: State<AppState>, root_id: String) -> CmdResult<Vec<InboxFile>> {
    Ok(state.engine.lock().unwrap().list_inbox(&root_id)?)
}

#[tauri::command(async)]
pub fn promote_inbox(app: AppHandle, state: State<AppState>, root_id: String, files: Vec<String>, name: String) -> CmdResult<Project> {
    let project = { state.engine.lock().unwrap().promote_inbox(&root_id, &files, &name)? };
    let _ = app.emit(
        "library://changed",
        serde_json::json!({ "rootId": root_id, "report": serde_json::Value::Null, "reason": "import", "newId": project.id }),
    );
    Ok(project)
}

#[tauri::command(async)]
pub fn promote_inbox_each(app: AppHandle, state: State<AppState>, root_id: String, items: Vec<PromoteItem>) -> CmdResult<PromoteReport> {
    let report = { state.engine.lock().unwrap().promote_inbox_each(&root_id, &items)? };
    if !report.created.is_empty() {
        let _ = app.emit(
            "library://changed",
            serde_json::json!({ "rootId": root_id, "report": serde_json::Value::Null, "reason": "import" }),
        );
    }
    Ok(report)
}

#[tauri::command(async)]
pub fn delete_inbox_file(app: AppHandle, state: State<AppState>, root_id: String, name: String) -> CmdResult<()> {
    state.engine.lock().unwrap().delete_inbox_file(&root_id, &name)?;
    let _ = app.emit("inbox://changed", serde_json::json!({ "rootId": root_id }));
    Ok(())
}

// ---- collections ---------------------------------------------------------------------

fn collections_changed(app: &AppHandle) {
    let _ = app.emit("collections://changed", serde_json::Value::Null);
}

#[tauri::command(async)]
pub fn get_collections(state: State<AppState>) -> Vec<Collection> {
    state.engine.lock().unwrap().collections()
}

#[tauri::command(async)]
pub fn create_collection(app: AppHandle, state: State<AppState>, name: String) -> CmdResult<Collection> {
    let c = { state.engine.lock().unwrap().create_collection(&name)? };
    collections_changed(&app);
    Ok(c)
}

#[tauri::command(async)]
pub fn rename_collection(app: AppHandle, state: State<AppState>, id: String, name: String) -> CmdResult<Collection> {
    let c = { state.engine.lock().unwrap().rename_collection(&id, &name)? };
    collections_changed(&app);
    Ok(c)
}

#[tauri::command(async)]
pub fn delete_collection(app: AppHandle, state: State<AppState>, id: String) -> CmdResult<()> {
    state.engine.lock().unwrap().delete_collection(&id)?;
    collections_changed(&app);
    Ok(())
}

#[tauri::command(async)]
pub fn add_to_collection(app: AppHandle, state: State<AppState>, id: String, project_ids: Vec<String>) -> CmdResult<Collection> {
    let c = { state.engine.lock().unwrap().add_to_collection(&id, &project_ids)? };
    collections_changed(&app);
    Ok(c)
}

#[tauri::command(async)]
pub fn remove_from_collection(app: AppHandle, state: State<AppState>, id: String, project_ids: Vec<String>) -> CmdResult<Collection> {
    let c = { state.engine.lock().unwrap().remove_from_collection(&id, &project_ids)? };
    collections_changed(&app);
    Ok(c)
}

#[tauri::command(async)]
pub fn reorder_collection(app: AppHandle, state: State<AppState>, id: String, order: Vec<String>) -> CmdResult<Collection> {
    let c = { state.engine.lock().unwrap().reorder_collection(&id, &order)? };
    collections_changed(&app);
    Ok(c)
}

#[tauri::command(async)]
pub fn get_smart_collections(state: State<AppState>) -> Vec<SmartCollection> {
    state.engine.lock().unwrap().smart_collections()
}

#[tauri::command(async)]
pub fn create_smart_collection(app: AppHandle, state: State<AppState>, name: String, query: ListQuery) -> CmdResult<SmartCollection> {
    let c = { state.engine.lock().unwrap().create_smart_collection(&name, query)? };
    collections_changed(&app);
    Ok(c)
}

#[tauri::command(async)]
pub fn update_smart_collection(
    app: AppHandle,
    state: State<AppState>,
    id: String,
    name: Option<String>,
    query: Option<ListQuery>,
) -> CmdResult<SmartCollection> {
    let c = { state.engine.lock().unwrap().update_smart_collection(&id, name.as_deref(), query)? };
    collections_changed(&app);
    Ok(c)
}

#[tauri::command(async)]
pub fn delete_smart_collection(app: AppHandle, state: State<AppState>, id: String) -> CmdResult<()> {
    state.engine.lock().unwrap().delete_smart_collection(&id)?;
    collections_changed(&app);
    Ok(())
}

#[tauri::command(async)]
pub fn list_smart_collection(state: State<AppState>, id: String, overrides: Option<ListQuery>) -> CmdResult<Vec<ProjectSummary>> {
    Ok(state.engine.lock().unwrap().list_smart_collection(&id, overrides.as_ref())?)
}

// ---- updates (APP-9) -----------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    available: bool,
    version: Option<String>,
    notes: Option<String>,
    date: Option<String>,
}

#[cfg(feature = "updater")]
fn none() -> UpdateInfo {
    UpdateInfo {
        available: false,
        version: None,
        notes: None,
        date: None,
    }
}

/// Private builds: asks the release feed (skipped in test mode so E2E stays deterministic).
#[cfg(feature = "updater")]
#[tauri::command]
pub async fn check_update(app: AppHandle) -> CmdResult<UpdateInfo> {
    use tauri_plugin_updater::UpdaterExt;
    if app.state::<AppState>().config.test_mode {
        return Ok(none());
    }
    let updater_err = |e: tauri_plugin_updater::Error| AppError {
        code: "updater",
        message: e.to_string(),
    };
    let update = app.updater().map_err(updater_err)?.check().await.map_err(updater_err)?;
    Ok(match update {
        Some(u) => UpdateInfo {
            available: true,
            version: Some(u.version.clone()),
            notes: u.body.clone(),
            date: u.date.map(|d| d.to_string()),
        },
        None => none(),
    })
}

/// Store and dev builds: no updater; the message says where updates come from.
#[cfg(not(feature = "updater"))]
#[tauri::command]
pub async fn check_update(_app: AppHandle) -> CmdResult<UpdateInfo> {
    Err(AppError {
        code: "updater",
        message: if cfg!(feature = "store") {
            "updates come from the Microsoft Store".into()
        } else {
            "this build has no updater".into()
        },
    })
}

/// Downloads and installs the pending update, then relaunches.
#[cfg(feature = "updater")]
#[tauri::command]
pub async fn install_update(app: AppHandle) -> CmdResult<()> {
    use tauri_plugin_updater::UpdaterExt;
    let updater_err = |e: tauri_plugin_updater::Error| AppError {
        code: "updater",
        message: e.to_string(),
    };
    let update = app
        .updater()
        .map_err(updater_err)?
        .check()
        .await
        .map_err(updater_err)?
        .ok_or(AppError {
            code: "updater",
            message: "no update available".into(),
        })?;
    update.download_and_install(|_, _| {}, || {}).await.map_err(updater_err)?;
    app.restart();
}

#[cfg(not(feature = "updater"))]
#[tauri::command]
pub async fn install_update(_app: AppHandle) -> CmdResult<()> {
    Err(AppError {
        code: "updater",
        message: "this build has no updater".into(),
    })
}

// ---- AI assistance (ADR-0003) ---------------------------------------------------------

/// The `ai` settings block plus whether a key is stored for its provider and what that
/// provider's own endpoint is; the key itself never crosses IPC in this direction.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiSettingsView {
    #[serde(flatten)]
    settings: AiSettings,
    has_key: bool,
    default_base_url: &'static str,
}

impl AiSettingsView {
    fn of(state: &AppState, settings: AiSettings) -> CmdResult<AiSettingsView> {
        Ok(AiSettingsView {
            has_key: state.ai_keys.get(settings.provider).map_err(key_err)?.is_some(),
            default_base_url: settings.provider.default_base_url(),
            settings,
        })
    }
}

/// The client for one call, with the key stored for the configured provider. The key is read
/// outside the engine lock (a credential store may ask the user); should the provider change
/// meanwhile, that key belongs to another service and is dropped, so the call ends as
/// `ai_disabled` instead of handing it over.
fn ai_provider(state: &AppState) -> CmdResult<SharedProvider> {
    let kind = state.engine.lock().unwrap().ai_settings().provider;
    let key = state.ai_keys.get(kind).map_err(key_err)?;
    let engine = state.engine.lock().unwrap();
    let key = key.filter(|_| engine.ai_settings().provider == kind);
    Ok(engine.ai_provider(key.as_deref())?)
}

fn key_err(e: String) -> AppError {
    AppError {
        code: "keyring",
        message: e,
    }
}

// ---- MCP server (ADR-0004) ---------------------------------------------------------------

#[tauri::command(async)]
pub fn get_mcp_settings(state: State<AppState>) -> McpSettings {
    state.engine.lock().unwrap().mcp_settings()
}

#[tauri::command(async)]
pub fn set_mcp_settings(app: AppHandle, state: State<AppState>, settings: McpSettings) -> CmdResult<McpSettings> {
    let saved = state.engine.lock().unwrap().set_mcp_settings(settings)?;
    state::apply_mcp_settings(&app);
    Ok(saved)
}

#[tauri::command(async)]
pub fn regenerate_mcp_token(app: AppHandle, state: State<AppState>) -> CmdResult<McpSettings> {
    let saved = state.engine.lock().unwrap().regenerate_mcp_token()?;
    state::apply_mcp_settings(&app);
    Ok(saved)
}

/// What agents changed over MCP, newest first (#103).
#[tauri::command(async)]
pub fn mcp_audit(state: State<AppState>, limit: Option<u32>, offset: Option<u32>) -> CmdResult<meshkeep_engine::audit::AuditPage> {
    Ok(state
        .engine
        .lock()
        .unwrap()
        .mcp_audit(limit.unwrap_or(50).clamp(1, 500), offset.unwrap_or(0))?)
}

/// Forgets that history. Nothing in a library changes.
#[tauri::command(async)]
pub fn clear_mcp_audit(state: State<AppState>) -> CmdResult<()> {
    Ok(state.engine.lock().unwrap().clear_mcp_audit()?)
}

/// Server state plus what the Settings page needs to write the client configuration: the
/// command that starts the stdio bridge (this executable, or its alias in an MSIX install,
/// see `mcp_bridge::client_command`) and the user's downloads folder (the usual first
/// import folder).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatusView {
    #[serde(flatten)]
    pub status: crate::mcp_host::McpStatus,
    pub exe_path: String,
    pub downloads_dir: Option<String>,
}

// ---- library conventions (#58) ---------------------------------------------------------------

/// The file's text as written, what it parses to, or why it does not parse.
#[derive(Serialize)]
pub struct ConventionsView {
    pub root_id: String,
    pub path: String,
    pub text: Option<String>,
    pub parsed: Option<Conventions>,
    pub error: Option<String>,
}

fn conventions_view(engine: &meshkeep_engine::Engine, root_id: &str) -> CmdResult<ConventionsView> {
    let root = engine.root(root_id)?;
    let text = engine.conventions_text(root_id)?;
    let (parsed, error) = match engine.conventions(root_id) {
        Ok(c) => (c, None),
        Err(e) => (None, Some(e.to_string())),
    };
    Ok(ConventionsView {
        root_id: root_id.to_string(),
        path: root
            .path
            .join(meshkeep_engine::conventions::CONVENTIONS_REL)
            .to_string_lossy()
            .into_owned(),
        text,
        parsed,
        error,
    })
}

#[tauri::command(async)]
pub fn get_conventions(state: State<AppState>, root_id: String) -> CmdResult<ConventionsView> {
    conventions_view(&state.engine.lock().unwrap(), &root_id)
}

/// Writes the text when it parses; an empty text removes the file.
#[tauri::command(async)]
pub fn set_conventions(state: State<AppState>, root_id: String, text: String) -> CmdResult<ConventionsView> {
    let mut engine = state.engine.lock().unwrap();
    engine.set_conventions_text(&root_id, &text)?;
    conventions_view(&engine, &root_id)
}

#[tauri::command(async)]
pub fn starter_conventions() -> String {
    meshkeep_engine::conventions::starter_text()
}

#[tauri::command]
pub async fn check_conventions(app: AppHandle, root_id: String) -> CmdResult<CheckReport> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let engine = state.engine.lock().unwrap();
        engine.check_conventions(&root_id).map_err(AppError::from)
    })
    .await
    .map_err(|e| AppError {
        code: "shell",
        message: e.to_string(),
    })?
}

#[tauri::command(async)]
pub fn mcp_status(app: AppHandle, state: State<AppState>) -> McpStatusView {
    let port = state.engine.lock().unwrap().mcp_settings().port;
    McpStatusView {
        status: state.mcp.status(port),
        exe_path: std::env::current_exe()
            .map(|p| crate::mcp_bridge::client_command(&p.to_string_lossy(), std::env::var("LOCALAPPDATA").ok().as_deref()))
            .unwrap_or_default(),
        downloads_dir: app.path().download_dir().ok().map(|p| p.to_string_lossy().into_owned()),
    }
}

#[tauri::command(async)]
pub fn get_network_settings(state: State<AppState>) -> NetworkSettings {
    state.engine.lock().unwrap().network_settings()
}

#[tauri::command(async)]
pub fn set_network_settings(state: State<AppState>, settings: NetworkSettings) -> CmdResult<NetworkSettings> {
    Ok(state.engine.lock().unwrap().set_network_settings(settings)?)
}

#[tauri::command(async)]
pub fn get_ai_settings(state: State<AppState>) -> CmdResult<AiSettingsView> {
    let settings = state.engine.lock().unwrap().ai_settings().clone();
    AiSettingsView::of(&state, settings)
}

#[tauri::command(async)]
pub fn set_ai_settings(state: State<AppState>, settings: AiSettings) -> CmdResult<AiSettingsView> {
    let settings = { state.engine.lock().unwrap().set_ai_settings(settings)? };
    AiSettingsView::of(&state, settings)
}

/// Stores the key of the configured provider in the OS credential store; `None` or an empty
/// string removes it. The keys of the other providers stay as they are. Never logged, never
/// returned.
#[tauri::command(async)]
pub fn set_ai_key(state: State<AppState>, key: Option<String>) -> CmdResult<bool> {
    let provider = state.engine.lock().unwrap().ai_settings().provider;
    state.ai_keys.set(provider, key.as_deref()).map_err(key_err)?;
    Ok(state.ai_keys.get(provider).map_err(key_err)?.is_some())
}

/// One tiny request against the configured provider. Runs off the UI thread and outside the
/// engine lock (only the provider handle is taken under it).
#[tauri::command]
pub async fn test_ai(app: AppHandle) -> CmdResult<AiTestReport> {
    let provider = ai_provider(&app.state::<AppState>())?;
    tauri::async_runtime::spawn_blocking(move || meshkeep_engine::Engine::ai_run_test(provider.as_ref()))
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })?
        .map_err(AppError::from)
}

/// Metadata suggestion for one project: inputs are gathered under the engine lock, the
/// network call runs without it so scans and queries keep flowing meanwhile.
#[tauri::command]
pub async fn suggest_metadata(app: AppHandle, project_id: String) -> CmdResult<MetadataSuggestion> {
    let (provider, prepared) = {
        let state = app.state::<AppState>();
        let provider = ai_provider(&state)?;
        let prepared = state.engine.lock().unwrap().ai_prepare_suggestion(&project_id)?;
        (provider, prepared)
    };
    tauri::async_runtime::spawn_blocking(move || meshkeep_engine::ai::run_suggestion(prepared, provider.as_ref()))
        .await
        .map_err(|e| AppError {
            code: "shell",
            message: e.to_string(),
        })?
        .map_err(AppError::from)
}
