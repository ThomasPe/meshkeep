//! The facade the application shell talks to. One instance per app; not thread-safe by
//! itself (wrap in a mutex in the shell), but every operation is short except `scan_root`.

use crate::ai::{self, AiProvider, AiSettings, AiTestReport, MetadataSuggestion, PreparedSuggestion, SharedProvider};
use crate::collections::{Collection, CollectionsStore, SmartCollection};
use crate::conventions::{self, CheckReport, Conventions, Deviation};
use crate::enrich;
use crate::error::{EngineError, Result};
use crate::hash;
use crate::hints;
use crate::import::{self, ImportItem, ImportProgress, ImportReport, ImportRequest, InboxFile};
use crate::index::{FileState, Index, ThumbSourceState};
use crate::model::{
    Facets, FileEntry, FileKind, FileThumb, FolderNode, LibraryRoot, ListQuery, Project, ProjectSummary, RootProblem, RootStatus,
    ScanReport, ScanSummary, Sidecar, SidecarStamp, SyncMode, TagCount, ThumbJob, ThumbLocation, ThumbSource, ThumbStats,
};
use crate::packed::{self, Located};
use crate::roots::RootsStore;
use crate::scan::{self, IgnoreMatcher, ScanOptions};
use crate::settings::{McpSettings, NetworkSettings, Settings, SettingsStore};
use crate::sidecar;
use crate::watch::WatchEvent;
use crate::{threemf, thumbs};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use time::OffsetDateTime;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ScanProgress {
    pub root_id: String,
    pub projects_found: u32,
}

/// Partial update of a project's metadata. `None` leaves a field unchanged.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct UpdateMetadata {
    pub title: Option<String>,
    pub creator: Option<String>,
    pub license: Option<String>,
    pub source_url: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub recommended_material: Option<String>,
    pub supports_required: Option<bool>,
    pub notes: Option<String>,
    /// Stamp from the last `get_project`; `None` means "I believe there is no sidecar".
    #[serde(default)]
    pub expected_stamp: Option<SidecarStamp>,
    /// Skip the conflict check (after the user chose to overwrite).
    #[serde(default)]
    pub force: bool,
}

/// One change applied to many projects at once (META-6). Tags are merged, not replaced;
/// `creator`/`license` set the field when `Some` (an empty string clears it).
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct BatchUpdate {
    #[serde(default)]
    pub add_tags: Vec<String>,
    #[serde(default)]
    pub remove_tags: Vec<String>,
    pub creator: Option<String>,
    pub license: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BatchFailure {
    pub project_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct BatchReport {
    pub updated: u32,
    pub failed: Vec<BatchFailure>,
}

/// One project that a creator suggestion covers (META-7 stage 1).
#[derive(Debug, Clone, Serialize)]
pub struct SuggestedProject {
    #[serde(flatten)]
    pub project: ProjectSummary,
    pub source: hints::HintSource,
    pub confidence: u8,
}

/// Projects without a creator, grouped by the creator the local heuristics propose.
#[derive(Debug, Clone, Serialize)]
pub struct CreatorSuggestion {
    pub creator: String,
    /// Best confidence among the group's projects.
    pub confidence: u8,
    pub projects: Vec<SuggestedProject>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct CreatorSuggestions {
    pub groups: Vec<CreatorSuggestion>,
    /// Projects without a creator for which nothing could be proposed.
    pub without_hint: u32,
    /// Projects whose only hint the user dismissed.
    pub dismissed: u32,
}

/// Progress of the hashing step of duplicate detection.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct HashProgress {
    pub done: u32,
    pub total: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateKind {
    /// The projects hold exactly the same model files (by content).
    Identical,
    /// The projects share some model files but differ in others.
    Overlap,
}

/// A model file of a duplicate-group member that exists, byte for byte, in other members.
#[derive(Debug, Clone, Serialize)]
pub struct SharedFile {
    pub rel_path: String,
    pub also_in: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DuplicateMember {
    #[serde(flatten)]
    pub project: ProjectSummary,
    /// How many of the group's shared files this project holds.
    pub shared_files: u32,
    /// All model files of this project.
    pub model_files: u32,
    /// Members whose model files all exist in this project (by content): the ones that can
    /// go when this one is kept. A project with a model the kept one lacks is never covered.
    pub covers: Vec<String>,
    /// This project's files that other members also hold, with those members.
    #[serde(default)]
    pub shared: Vec<SharedFile>,
}

/// Where `move_files` puts the files: a folder of a root, which may be an existing project
/// or become one.
#[derive(Debug, Clone, Deserialize)]
pub struct MoveFilesDest {
    pub root_id: String,
    #[serde(default)]
    pub rel: String,
}

/// What `organize` did or would do (#58).
#[derive(Debug, Clone, Serialize, Default)]
pub struct OrganizeReport {
    pub dry_run: bool,
    /// Fixable deviations (folder, title, tags); with `dry_run` the whole plan.
    pub planned: Vec<Deviation>,
    pub applied: Vec<Deviation>,
    pub failed: Vec<BatchFailure>,
    /// Deviations only a person can settle (licenses).
    pub skipped: Vec<Deviation>,
}

/// Progress of packing or unpacking one project (LIB-9): file `index` of `total`.
#[derive(Debug, Clone, Serialize)]
pub struct PackProgress {
    pub project_id: String,
    /// "pack", "verify" or "unpack".
    pub phase: String,
    pub index: u32,
    pub total: u32,
    pub name: String,
}

/// Outcome of packing or unpacking several projects (LIB-9). The byte counts cover the
/// projects that succeeded: what their folders held before and hold now.
#[derive(Debug, Clone, Serialize, Default)]
pub struct PackReport {
    pub projects: Vec<Project>,
    pub failed: Vec<BatchFailure>,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct MoveFilesReport {
    /// New relative paths (inside the destination project) of the files that moved.
    pub moved: Vec<String>,
    pub failed: Vec<BatchFailure>,
    /// The source after the move; `None` when it stopped being a project and was dropped.
    pub source: Option<Project>,
    /// The destination; `None` when the folder holds no model (nothing moved there yet).
    pub dest: Option<Project>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DuplicateGroup {
    pub kind: DuplicateKind,
    /// Distinct model files (by content) that at least two members share.
    pub files: u32,
    /// Their size, counted once.
    pub bytes: u64,
    pub members: Vec<DuplicateMember>,
}

/// Outcome of duplicate detection (LIB-8).
#[derive(Debug, Clone, Serialize, Default)]
pub struct DuplicateReport {
    pub groups: Vec<DuplicateGroup>,
    /// Model files considered (same size as a file in another project).
    pub candidates: u32,
    /// Files hashed in this run (the rest came from the cache).
    pub hashed: u32,
}

/// Outcome of moving projects into another folder (IMP-7): the projects under their new
/// ids plus the ones that stayed put and why (name taken, offline), one bad row never
/// stops the rest.
#[derive(Debug, Clone, Serialize, Default)]
pub struct MoveReport {
    pub moved: Vec<Project>,
    pub failed: Vec<BatchFailure>,
}

/// One inbox file that becomes a project of its own (IMP-3, "make separate projects").
#[derive(Debug, Clone, Deserialize)]
pub struct PromoteItem {
    pub file: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PromoteFailure {
    pub file: String,
    pub message: String,
}

/// Outcome of a batch promote: every created project plus the files that stayed in the
/// inbox and why (name taken, file gone), so one bad row does not undo the others.
#[derive(Debug, Clone, Serialize, Default)]
pub struct PromoteReport {
    pub created: Vec<Project>,
    pub failed: Vec<PromoteFailure>,
}

/// How files leave a library. The default moves them to the OS trash / recycle bin
/// (IMP-5); tests inject a plain remove.
pub type Deleter = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

fn trash_deleter() -> Deleter {
    Arc::new(|p: &Path| trash::delete(p).map_err(|e| std::io::Error::other(e.to_string())))
}

/// The part of an import that needs no engine: the root's path, the deleter and the scan
/// options. The shell runs [`ImportPlan::run`] without holding the engine lock, so the
/// window stays usable while archives are unpacked and files copied (the slow part of a
/// large import).
pub struct ImportPlan {
    root_path: PathBuf,
    deleter: Deleter,
    scan_opts: ScanOptions,
}

impl ImportPlan {
    /// Validates every target, then unpacks and copies (`import::execute`). Pure file work.
    pub fn run(&self, req: &ImportRequest, progress: impl FnMut(ImportProgress)) -> Result<ImportReport> {
        import::execute(&self.root_path, req, &self.deleter, &self.scan_opts, progress)
    }
}

/// What a scan needs from the engine, taken under the lock by [`Engine::scan_job`]. The walk
/// over the disk is the slow part of a scan (a cold disk, a share) and needs no engine, so
/// the shell can run it without the lock and the window keeps answering meanwhile;
/// [`Engine::finish_scan`] puts the result into the index. `SharedEngine::scan_root` is the
/// three steps in one call.
pub struct ScanJob {
    root: LibraryRoot,
    opts: ScanOptions,
    trigger: String,
    /// `Index::revision` when the job was made.
    revision: u64,
    started: Instant,
}

/// What [`ScanJob::walk`] found on disk, or why the root could not be read.
pub struct ScanWalk(Result<scan::ScanOutcome>);

impl ScanJob {
    /// Reads the root from disk. Never writes.
    pub fn walk(&self, mut progress: impl FnMut(ScanProgress)) -> ScanWalk {
        ScanWalk(scan::scan_root(&self.root.id, &self.root.path, &self.opts, |n| {
            progress(ScanProgress {
                root_id: self.root.id.clone(),
                projects_found: n,
            })
        }))
    }
}

/// Where "use this view as preview" saves its picture inside a project (VIEW-4).
pub const VIEW_PREVIEW_REL: &str = ".meshkeep/preview.png";

/// Something the engine repaired by itself when it started, for the window to say (#135).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StartupNotice {
    /// One of the app's own files (`roots.json`, ...) could not be read. The app started
    /// from that file's defaults; its content is kept next to it under the name `kept`.
    StoreReset { file: String, kept: String },
    /// The index was damaged and has been made again; every folder is read anew.
    IndexRebuilt,
}

pub struct Engine {
    data_dir: PathBuf,
    roots: RootsStore,
    index: Index,
    collections: CollectionsStore,
    settings: SettingsStore,
    scan_opts: ScanOptions,
    deleter: Deleter,
    /// Replaces the hosted AI client (tests, `MESHKEEP_AI_MOCK`); the key gate stays.
    ai_override: Option<SharedProvider>,
    /// Model pages read this session, by URL (META-7 stage 2); a page is loaded once.
    page_cache: HashMap<String, enrich::Parsed>,
    /// Replaces the HTTP fetch (tests): URL -> HTML.
    page_override: Option<PageFetcher>,
    /// Replaces the picture download (tests): URL -> bytes.
    image_override: Option<ImageFetcher>,
    /// Roots in watch mode whose folder cannot be watched, with the note shown for them
    /// (`set_watch_error`). Kept apart from `last_error` because a good scan does not end it.
    watch_errors: HashMap<String, String>,
    startup_notices: Vec<StartupNotice>,
}

/// A stand-in for the network, see `Engine::set_page_fetcher`.
pub type PageFetcher = Box<dyn Fn(&str) -> Result<String> + Send>;
/// The same for a page's cover picture, see `Engine::set_image_fetcher`.
pub type ImageFetcher = Box<dyn Fn(&str) -> Result<Vec<u8>> + Send>;
/// Where the model page's cover picture is saved inside a project, without the extension.
pub const PAGE_COVER_STEM: &str = ".meshkeep/cover";
const PAGE_COVER_EXTS: &[&str] = &["jpg", "png", "webp"];

impl Engine {
    pub fn open(data_dir: &Path) -> Result<Engine> {
        std::fs::create_dir_all(data_dir).map_err(crate::error::io_err(data_dir))?;
        let roots = RootsStore::open(data_dir)?;
        let collections = CollectionsStore::open(data_dir)?;
        let settings = SettingsStore::open(data_dir)?;
        // What had to be repaired to get here (#135); the window says it once.
        let mut startup_notices: Vec<StartupNotice> = [
            ("roots.json", roots.set_aside()),
            ("collections.json", collections.set_aside()),
            ("settings.json", settings.set_aside()),
        ]
        .into_iter()
        .filter_map(|(file, kept)| {
            Some(StartupNotice::StoreReset {
                file: file.to_string(),
                kept: kept?.to_string(),
            })
        })
        .collect();
        let index_path = data_dir.join("index.sqlite");
        // Without the list of folders the index describes projects of roots nobody knows any
        // more; it is a cache, so it starts empty with them.
        if roots.set_aside().is_some() {
            Index::discard(&index_path)?;
        }
        let (mut index, index_rebuilt) = Index::open_or_rebuild(&index_path)?;
        if index_rebuilt {
            startup_notices.push(StartupNotice::IndexRebuilt);
        }
        // the index copies the favorites from the file that starts empty now
        if collections.set_aside().is_some() {
            index.clear_favorites()?;
        }
        let scan_opts = ScanOptions {
            ignore: settings.get().ignore.clone(),
            container_dirs: settings.get().container_dirs.clone(),
        };
        // copies of packed entries handed to other programs in the last session (LIB-9)
        let _ = std::fs::remove_dir_all(data_dir.join(OPENED_DIR));
        // previews of projects and files that are gone since (deleted, moved, renamed); the
        // records of projects that are gone go first, or their pictures would stay for good
        if let Err(e) = index.prune_thumbs() {
            tracing::warn!("thumbnail records of removed projects stay: {e}");
        }
        if let Ok(keys) = index.thumb_keys() {
            thumbs::sweep(data_dir, &keys.into_iter().map(|(_, key)| key).collect());
        }
        Ok(Engine {
            data_dir: data_dir.to_path_buf(),
            roots,
            index,
            collections,
            settings,
            scan_opts,
            deleter: trash_deleter(),
            ai_override: None,
            page_cache: HashMap::new(),
            page_override: None,
            image_override: None,
            watch_errors: HashMap::new(),
            startup_notices,
        })
    }

    /// What the engine repaired to start: a store file it could not read, an index it had
    /// to build again. Empty on a normal start.
    pub fn startup_notices(&self) -> &[StartupNotice] {
        &self.startup_notices
    }

    /// The window has asked for the notices, so the user gets to read them. Until then a
    /// store that was set aside stays noted next to its file (`fsutil::read_store`), and the
    /// next start says it again and does again what follows from it: a start that failed
    /// after the file was moved, or was ended before its window came up, used to leave an
    /// app without folders, with the index of the old ones, and not a word about why.
    pub fn startup_notices_told(&self) {
        if !self.startup_notices.iter().any(|n| matches!(n, StartupNotice::StoreReset { .. })) {
            return;
        }
        for file in ["roots.json", "collections.json", "settings.json"] {
            crate::fsutil::settle_store(&self.data_dir.join(file));
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Replaces the trash-based deleter (tests, or a future "delete permanently" setting).
    pub fn set_deleter(&mut self, deleter: Deleter) {
        self.deleter = deleter;
    }

    pub fn ignore_patterns(&self) -> &[String] {
        &self.scan_opts.ignore
    }

    pub fn set_ignore_patterns(&mut self, patterns: Vec<String>) -> Result<()> {
        IgnoreMatcher::new(&patterns)?; // validate
        self.settings.update(|s| s.ignore = patterns.clone())?;
        self.scan_opts.ignore = patterns;
        Ok(())
    }

    pub fn settings(&self) -> &Settings {
        self.settings.get()
    }

    pub fn thumb_location(&self) -> ThumbLocation {
        self.settings.get().thumb_location
    }

    /// Switching the location keeps existing previews where they are; they are found by
    /// `thumbnail_path` either way and re-created at the new place when their source changes.
    pub fn set_thumb_location(&mut self, location: ThumbLocation) -> Result<ThumbLocation> {
        self.settings.update(|s| s.thumb_location = location)?;
        Ok(location)
    }

    /// Sub-folder names that mark a download bundle (see `scan::DEFAULT_CONTAINER_DIRS`).
    pub fn container_dirs(&self) -> &[String] {
        &self.scan_opts.container_dirs
    }

    pub fn set_container_dirs(&mut self, names: Vec<String>) -> Result<()> {
        let clean: Vec<String> = names.into_iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
        self.settings.update(|s| s.container_dirs = clean.clone())?;
        self.scan_opts.container_dirs = clean;
        Ok(())
    }

    // ---- opt-in network features (META-7 stage 2) ---------------------------------------

    /// Tests hand in pages instead of the network.
    pub fn set_page_fetcher(&mut self, f: PageFetcher) {
        self.page_override = Some(f);
    }

    /// Tests hand in picture bytes instead of the network.
    pub fn set_image_fetcher(&mut self, f: ImageFetcher) {
        self.image_override = Some(f);
    }

    /// The page a project points at: its source link, else the best link hint.
    pub fn model_page_url(&self, project_id: &str) -> Result<Option<String>> {
        let p = self.online_project(project_id)?;
        if let Some(u) = p.source_url.as_deref().filter(|u| enrich::host_allowed(u)) {
            return Ok(Some(u.to_string()));
        }
        let dir = self.project_dir(&p)?;
        Ok(detect_hints(&p, &dir, &[])
            .source_url
            .into_iter()
            .map(|h| h.value)
            .find(|u| enrich::host_allowed(u)))
    }

    fn load_page(&mut self, url: &str) -> Result<(enrich::Parsed, bool)> {
        if let Some(p) = self.page_cache.get(url) {
            return Ok((p.clone(), true));
        }
        let html = match &self.page_override {
            Some(f) => f(url)?,
            None => enrich::fetch_html(url)?,
        };
        let parsed = enrich::parse(url, &html);
        self.page_cache.insert(url.to_string(), parsed.clone());
        Ok((parsed, false))
    }

    fn page_suggestion(&self, url: &str, parsed: &enrich::Parsed, cached: bool) -> Result<enrich::PageSuggestion> {
        let known: std::collections::HashSet<String> = self.index.tag_counts(None)?.into_iter().map(|t| t.tag).collect();
        Ok(enrich::PageSuggestion {
            title: parsed.title.clone(),
            creator: parsed.creator.clone(),
            license: parsed.license.clone(),
            description: parsed.description.clone(),
            new_tags: parsed.tags.iter().filter(|t| !known.contains(*t)).cloned().collect(),
            tags: parsed.tags.clone(),
            image: parsed.image.clone().filter(|u| enrich::image_allowed(u)),
            url: url.to_string(),
            site: parsed.site.clone(),
            cached,
        })
    }

    /// Loads the model page of one project (opt-in) and returns what it says, as a suggestion.
    pub fn fetch_model_page(&mut self, project_id: &str) -> Result<enrich::PageSuggestion> {
        if !self.settings.get().network.fetch_model_pages {
            return Err(EngineError::PageFetchDisabled);
        }
        let url = self
            .model_page_url(project_id)?
            .ok_or_else(|| EngineError::PageFetch("the project has no link to a supported model site".into()))?;
        let (parsed, cached) = self.load_page(&url)?;
        self.page_suggestion(&url, &parsed, cached)
    }

    /// First step of fetching a model page's cover picture: checks the opt-in and names the
    /// page and, when that page was read this session, its picture link. The download itself
    /// (`enrich::download_cover`) needs no engine, so callers do it without holding it.
    pub fn page_cover_source(&self, project_id: &str) -> Result<(String, Option<String>)> {
        if !self.settings.get().network.fetch_model_pages {
            return Err(EngineError::PageFetchDisabled);
        }
        self.online_project(project_id)?;
        let url = self
            .model_page_url(project_id)?
            .ok_or_else(|| EngineError::PageFetch("the project has no link to a supported model site".into()))?;
        let known = self
            .page_cache
            .get(&url)
            .and_then(|p| p.image.clone())
            .filter(|u| enrich::image_allowed(u));
        Ok((url, known))
    }

    /// Last step: saves the downloaded picture as `.meshkeep/cover.<ext>` inside the project
    /// and makes it the preview. The file travels with the project: unlike a rendered preview
    /// it cannot be reproduced once the page is gone.
    pub fn store_page_cover(&mut self, project_id: &str, page_url: &str, cover: enrich::Cover) -> Result<Project> {
        if !self.settings.get().network.fetch_model_pages {
            return Err(EngineError::PageFetchDisabled);
        }
        if let Some(page) = cover.page {
            self.page_cache.insert(page_url.to_string(), page);
        }
        let ext = enrich::image_kind(&cover.bytes)
            .ok_or_else(|| EngineError::PageFetch(format!("the picture of {page_url} is not a JPEG, PNG or WebP")))?;
        let current = self.online_project(project_id)?;
        self.write_app_preview(&current, &format!("{PAGE_COVER_STEM}.{ext}"), &cover.bytes)
    }

    /// Downloads the cover picture of the project's model page (opt-in like the page itself)
    /// and makes it the preview. Only called after the user (or an agent with write access)
    /// asked. Holds the engine for the download; the shell uses the two steps above instead.
    pub fn set_page_thumbnail(&mut self, project_id: &str) -> Result<Project> {
        let (url, known) = self.page_cover_source(project_id)?;
        let cover = enrich::cover_bytes(
            &url,
            known.as_deref(),
            |u| match &self.page_override {
                Some(f) => f(u),
                None => enrich::fetch_html(u),
            },
            |u| match &self.image_override {
                Some(f) => f(u),
                None => enrich::fetch_image(u),
            },
        )?;
        self.store_page_cover(project_id, &url, cover)
    }

    /// Writes a picture the app keeps for a preview into the project (`rel` under
    /// `.meshkeep`) and points the sidecar at it. The other such pictures go only once the
    /// sidecar is written: if that fails, the project is left as it was.
    fn write_app_preview(&mut self, current: &Project, rel: &str, bytes: &[u8]) -> Result<Project> {
        let dir = self.project_dir(current)?;
        let path = dir.join(rel);
        let parent = path.parent().expect("preview path has a parent");
        std::fs::create_dir_all(parent).map_err(|e| EngineError::Io {
            path: parent.to_path_buf(),
            source: e,
        })?;
        let replaces_itself = path.is_file();
        let tmp = parent.join(format!(".preview.{}.tmp", std::process::id()));
        let written = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, &path));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_dir(parent); // only when empty
            return Err(EngineError::Io { path, source: e });
        }
        match self.write_sidecar_thumbnail(current, Some(rel.to_string())) {
            Ok(p) => {
                Self::drop_app_previews(&dir, Some(rel))?;
                Ok(p)
            }
            Err(e) => {
                // nothing points at the new file; one that replaced itself stays, it is still in use
                if !replaces_itself {
                    let _ = std::fs::remove_file(&path);
                    let _ = std::fs::remove_dir(parent);
                }
                Err(e)
            }
        }
    }

    /// Removes the pictures the app keeps under `.meshkeep` for a preview (the viewer capture,
    /// a page cover) except `keep`, and the folder once it is empty.
    fn drop_app_previews(dir: &Path, keep: Option<&str>) -> Result<()> {
        let covers = PAGE_COVER_EXTS.iter().map(|e| format!("{PAGE_COVER_STEM}.{e}"));
        for rel in std::iter::once(VIEW_PREVIEW_REL.to_string()).chain(covers) {
            let path = dir.join(&rel);
            if keep != Some(rel.as_str()) && path.is_file() {
                std::fs::remove_file(&path).map_err(|e| EngineError::Io { path, source: e })?;
            }
        }
        let _ = std::fs::remove_dir(dir.join(".meshkeep")); // only when empty
        Ok(())
    }

    /// Warms the page cache for many projects, one request per second; the creator
    /// suggestions and the hints then show what the pages said.
    pub fn fetch_model_pages(
        &mut self,
        project_ids: &[String],
        mut progress: impl FnMut(enrich::EnrichProgress),
    ) -> Result<enrich::EnrichReport> {
        if !self.settings.get().network.fetch_model_pages {
            return Err(EngineError::PageFetchDisabled);
        }
        let total = project_ids.len() as u32;
        let mut report = enrich::EnrichReport::default();
        let mut last_request: Option<std::time::Instant> = None;
        for (i, id) in project_ids.iter().enumerate() {
            progress(enrich::EnrichProgress { done: i as u32, total });
            let url = match self.model_page_url(id) {
                Ok(Some(u)) => u,
                Ok(None) => {
                    report.no_link += 1;
                    continue;
                }
                Err(e) => {
                    report.failed.push(BatchFailure {
                        project_id: id.clone(),
                        message: e.to_string(),
                    });
                    continue;
                }
            };
            if self.page_cache.contains_key(&url) {
                report.cached += 1;
                continue;
            }
            if self.page_override.is_none() {
                if let Some(t) = last_request {
                    let since = t.elapsed();
                    if since < std::time::Duration::from_secs(1) {
                        std::thread::sleep(std::time::Duration::from_secs(1) - since);
                    }
                }
                last_request = Some(std::time::Instant::now());
            }
            match self.load_page(&url) {
                Ok(_) => report.fetched += 1,
                Err(e) => report.failed.push(BatchFailure {
                    project_id: id.clone(),
                    message: e.to_string(),
                }),
            }
        }
        progress(enrich::EnrichProgress { done: total, total });
        Ok(report)
    }

    /// What a cached page says about a project, folded into its hints.
    fn page_hints(&self, project: &Project, h: &mut hints::Hints) {
        let url = project
            .source_url
            .clone()
            .filter(|u| enrich::host_allowed(u))
            .or_else(|| h.source_url.iter().map(|x| x.value.clone()).find(|u| enrich::host_allowed(u)));
        let Some(parsed) = url.as_deref().and_then(|u| self.page_cache.get(u)) else {
            return;
        };
        if let Some(c) = &parsed.creator {
            h.creator.insert(
                0,
                hints::Hint {
                    value: c.clone(),
                    source: hints::HintSource::ModelPage,
                    confidence: 95,
                },
            );
        }
        if let Some(l) = &parsed.license {
            h.license.insert(
                0,
                hints::Hint {
                    value: l.clone(),
                    source: hints::HintSource::ModelPage,
                    confidence: 95,
                },
            );
        }
    }

    /// Reads a model page by URL (allow-listed hosts only) and returns what it says, for an
    /// agent that found the link itself. Needs the "load model pages" setting like the rest.
    pub fn fetch_page(&mut self, url: &str) -> Result<enrich::PageSuggestion> {
        if !self.settings.get().network.fetch_model_pages {
            return Err(EngineError::PageFetchDisabled);
        }
        if !enrich::host_allowed(url) {
            return Err(EngineError::PageFetch(format!("{url}: not a supported model site")));
        }
        let (parsed, cached) = self.load_page(url)?;
        self.page_suggestion(url, &parsed, cached)
    }

    // ---- conventions (#58) -------------------------------------------------------------

    /// The root's conventions, `None` without a file; a malformed file is an error.
    pub fn conventions(&self, root_id: &str) -> Result<Option<Conventions>> {
        let root = self.root(root_id)?;
        conventions::read(&root.path)
    }

    /// The file as text, for the editor.
    pub fn conventions_text(&self, root_id: &str) -> Result<Option<String>> {
        let root = self.root(root_id)?;
        conventions::read_text(&root.path)
    }

    /// Writes the text after it parsed; an empty text removes the file.
    pub fn set_conventions_text(&mut self, root_id: &str, text: &str) -> Result<Option<Conventions>> {
        let root = self.root(root_id)?;
        if root.status == RootStatus::Offline {
            return Err(EngineError::RootOffline(root.path));
        }
        if text.trim().is_empty() {
            let path = root.path.join(conventions::CONVENTIONS_REL);
            if path.exists() {
                std::fs::remove_file(&path).map_err(crate::error::io_err(&path))?;
                let _ = std::fs::remove_dir(path.parent().expect("has parent"));
            }
            return Ok(None);
        }
        conventions::write_text(&root.path, text)?;
        conventions::read(&root.path)
    }

    /// One paragraph per root with conventions (or a note that its file is broken), for
    /// MCP clients; empty when no root has any.
    pub fn conventions_summary(&self) -> String {
        let mut out = Vec::new();
        for r in self.roots.list() {
            match conventions::read(&r.path) {
                Ok(Some(c)) => out.push(conventions::describe(&r.path, &c)),
                Ok(None) => {}
                Err(e) => out.push(format!(
                    "The conventions file of the library at {} is invalid and ignored: {e}",
                    r.path.display()
                )),
            }
        }
        out.join("\n\n")
    }

    fn tag_rules_for(&self, root_id: &str) -> Option<conventions::TagRules> {
        let root = self.roots.get(root_id)?;
        conventions::read(&root.path).ok().flatten().map(|c| c.metadata.tags)
    }

    /// Where every project of the root deviates from its conventions: wrong folder, a
    /// title the rules would clean, a license outside the list, tags not in the format.
    pub fn check_conventions(&self, root_id: &str) -> Result<CheckReport> {
        let root = self.root(root_id)?;
        let conv = conventions::read(&root.path)?.unwrap_or_default();
        let summaries = self.index.list(
            &ListQuery {
                root_id: Some(root_id.to_string()),
                ..Default::default()
            },
            None,
        )?;
        let mut per_creator: HashMap<String, u32> = HashMap::new();
        for s in &summaries {
            if let Some(c) = s.creator.as_deref().map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty()) {
                *per_creator.entry(c).or_default() += 1;
            }
        }
        let mut report = CheckReport {
            root_id: root_id.to_string(),
            ..Default::default()
        };
        for s in &summaries {
            if s.rel_path.is_empty() || s.rel_path.starts_with(&format!("{}/", import::INBOX_DIR)) {
                continue;
            }
            let Some(p) = self.index.project(&s.id)? else { continue };
            report.checked += 1;
            let count = p
                .creator
                .as_deref()
                .map(|c| per_creator.get(&c.trim().to_lowercase()).copied().unwrap_or(0))
                .unwrap_or(0);
            if let Some(parent) = conventions::expected_parent(&conv.layout, p.creator.as_deref(), count) {
                let current_parent = p.rel_path.rsplit_once('/').map(|(a, _)| a).unwrap_or("");
                if current_parent != parent {
                    let name = p.rel_path.rsplit('/').next().unwrap_or(&p.rel_path);
                    report.deviations.push(Deviation {
                        project_id: p.id.clone(),
                        rel_path: p.rel_path.clone(),
                        kind: "folder".into(),
                        current: p.rel_path.clone(),
                        expected: format!("{parent}/{name}"),
                        fixable: true,
                    });
                }
            }
            if !conv.titles.strip.is_empty() {
                if let Some(cleaned) = conventions::clean_title(&p.title, &conv.titles.strip) {
                    report.deviations.push(Deviation {
                        project_id: p.id.clone(),
                        rel_path: p.rel_path.clone(),
                        kind: "title".into(),
                        current: p.title.clone(),
                        expected: cleaned,
                        fixable: true,
                    });
                }
            }
            if !conv.metadata.licenses.is_empty() {
                if let Some(l) = p.license.as_deref().filter(|l| !l.trim().is_empty()) {
                    if !conv.metadata.licenses.iter().any(|a| a.eq_ignore_ascii_case(l.trim())) {
                        report.deviations.push(Deviation {
                            project_id: p.id.clone(),
                            rel_path: p.rel_path.clone(),
                            kind: "license".into(),
                            current: l.to_string(),
                            expected: conv
                                .metadata
                                .license_default
                                .clone()
                                .unwrap_or_else(|| format!("one of {}", conv.metadata.licenses.join(", "))),
                            fixable: false,
                        });
                    }
                }
            }
            if conv.metadata.tags.case.is_some() || conv.metadata.tags.separator.is_some() {
                let mut normalized: Vec<String> = p
                    .tags
                    .iter()
                    .map(|t| conventions::normalize_tag(t, &conv.metadata.tags))
                    .filter(|t| !t.is_empty())
                    .collect();
                normalized.sort();
                normalized.dedup();
                if normalized != p.tags {
                    report.deviations.push(Deviation {
                        project_id: p.id.clone(),
                        rel_path: p.rel_path.clone(),
                        kind: "tags".into(),
                        current: p.tags.join(", "),
                        expected: normalized.join(", "),
                        fixable: true,
                    });
                }
            }
        }
        Ok(report)
    }

    /// Fixes the fixable deviations: titles and tags through the sidecar, folders through
    /// `move_projects` (grouped by destination). With `dry_run` only the plan comes back.
    pub fn organize(&mut self, root_id: &str, dry_run: bool) -> Result<OrganizeReport> {
        let check = self.check_conventions(root_id)?;
        let mut report = OrganizeReport {
            dry_run,
            ..Default::default()
        };
        for d in &check.deviations {
            match d.kind.as_str() {
                "folder" | "title" | "tags" => report.planned.push(d.clone()),
                _ => report.skipped.push(d.clone()),
            }
        }
        if dry_run {
            return Ok(report);
        }
        // titles and tags first (ids are stable), folders last (ids change)
        for d in check.deviations.iter().filter(|d| d.kind == "title" || d.kind == "tags") {
            let result = (|| -> Result<()> {
                let p = self.get_project(&d.project_id)?;
                let upd = UpdateMetadata {
                    title: (d.kind == "title").then(|| d.expected.clone()),
                    tags: (d.kind == "tags").then(|| {
                        d.expected
                            .split(',')
                            .map(|t| t.trim().to_string())
                            .filter(|t| !t.is_empty())
                            .collect()
                    }),
                    expected_stamp: p.sidecar_stamp,
                    ..Default::default()
                };
                self.update_metadata(&d.project_id, upd)?;
                Ok(())
            })();
            match result {
                Ok(()) => report.applied.push(d.clone()),
                Err(e) => report.failed.push(BatchFailure {
                    project_id: d.project_id.clone(),
                    message: e.to_string(),
                }),
            }
        }
        let mut by_dest: BTreeMap<String, Vec<Deviation>> = BTreeMap::new();
        for d in check.deviations.iter().filter(|d| d.kind == "folder") {
            let parent = d.expected.rsplit_once('/').map(|(a, _)| a).unwrap_or("").to_string();
            by_dest.entry(parent).or_default().push(d.clone());
        }
        for (dest, ds) in by_dest {
            let ids: Vec<String> = ds.iter().map(|d| d.project_id.clone()).collect();
            match self.move_projects(&ids, root_id, &dest) {
                Ok(r) => {
                    let failed: std::collections::HashSet<String> = r.failed.iter().map(|f| f.project_id.clone()).collect();
                    for d in ds {
                        if failed.contains(&d.project_id) {
                            continue;
                        }
                        report.applied.push(d);
                    }
                    report.failed.extend(r.failed);
                }
                Err(e) => {
                    for d in ds {
                        report.failed.push(BatchFailure {
                            project_id: d.project_id,
                            message: e.to_string(),
                        });
                    }
                }
            }
        }
        Ok(report)
    }

    pub fn mcp_settings(&self) -> McpSettings {
        self.settings.get().mcp.clone()
    }

    /// Stores the MCP settings; enabling the server for the first time mints the token.
    pub fn set_mcp_settings(&mut self, mut mcp: McpSettings) -> Result<McpSettings> {
        if mcp.port < 1024 {
            return Err(EngineError::NotAllowed(format!(
                "port {} is reserved; choose one above 1023",
                mcp.port
            )));
        }
        if mcp.enabled && mcp.token.trim().is_empty() {
            mcp.token = new_mcp_token();
        }
        if !mcp.allow_writes {
            mcp.allow_deletes = false;
        }
        mcp.import_dirs.retain(|d| !d.as_os_str().is_empty());
        mcp.import_dirs.dedup();
        self.settings.update(|s| s.mcp = mcp)?;
        Ok(self.mcp_settings())
    }

    /// What agents changed over MCP, newest first (#103).
    pub fn mcp_audit(&self, limit: u32, offset: u32) -> Result<crate::audit::AuditPage> {
        crate::audit::read(&self.data_dir, limit, offset)
    }

    /// Forgets that history; the libraries are not touched.
    pub fn clear_mcp_audit(&mut self) -> Result<()> {
        crate::audit::clear(&self.data_dir)
    }

    /// A fresh token; clients configured with the old one stop working at once.
    pub fn regenerate_mcp_token(&mut self) -> Result<McpSettings> {
        let token = new_mcp_token();
        self.settings.update(|s| s.mcp.token = token)?;
        Ok(self.mcp_settings())
    }

    pub fn network_settings(&self) -> NetworkSettings {
        self.settings.get().network
    }

    pub fn set_network_settings(&mut self, network: NetworkSettings) -> Result<NetworkSettings> {
        self.settings.update(|s| s.network = network)?;
        Ok(network)
    }

    // ---- AI assistance (ADR-0003) -------------------------------------------------------

    pub fn ai_settings(&self) -> &AiSettings {
        &self.settings.get().ai
    }

    pub fn set_ai_settings(&mut self, settings: AiSettings) -> Result<AiSettings> {
        let clean = settings.normalized()?;
        self.settings.update(|s| s.ai = clean.clone())?;
        Ok(clean)
    }

    /// Installs a provider used instead of the hosted client. Calls still require a key.
    pub fn set_ai_provider(&mut self, provider: Option<SharedProvider>) {
        self.ai_override = provider;
    }

    /// The provider for one call. `AiDisabled` without a key, whatever provider is installed:
    /// that is the "no key, no network" rule (spec 04-quality) in one place. The key must be
    /// the one stored for the configured service (`ai_settings().provider`).
    pub fn ai_provider(&self, api_key: Option<&str>) -> Result<SharedProvider> {
        let key = api_key.map(str::trim).filter(|k| !k.is_empty()).ok_or(EngineError::AiDisabled)?;
        if let Some(p) = &self.ai_override {
            return Ok(p.clone());
        }
        ai::provider_for(self.ai_settings(), key)
    }

    /// Collects the inputs for a suggestion (thumbnail, file list, README and license text,
    /// sidecar, tag vocabulary) and looks the answer up in the cache. Fast; runs under the engine lock.
    pub fn ai_prepare_suggestion(&self, project_id: &str) -> Result<PreparedSuggestion> {
        let p = self.online_project(project_id)?;
        let dir = self.project_dir(&p)?;
        let thumb = p.thumb.as_deref().and_then(|k| self.thumbnail_path(k).ok());
        let vocab = self.index.tag_counts(None)?;
        ai::prepare(
            &self.data_dir,
            &p,
            &dir,
            thumb.as_deref(),
            &vocab,
            self.ai_settings().effective_model(),
            &|f| {
                located_in(&p, &dir, &f.rel_path)
                    .read_head(256 << 10)
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
            },
        )
    }

    /// Prepare, call, validate and cache in one go. The shell splits this so the network
    /// call runs outside the engine lock.
    pub fn ai_suggest_metadata(&self, project_id: &str, api_key: Option<&str>) -> Result<MetadataSuggestion> {
        let provider = self.ai_provider(api_key)?;
        let prepared = self.ai_prepare_suggestion(project_id)?;
        ai::run_suggestion(prepared, provider.as_ref())
    }

    /// One tiny request to prove the key, endpoint and model work together.
    pub fn ai_test_connection(&self, api_key: Option<&str>) -> Result<AiTestReport> {
        let provider = self.ai_provider(api_key)?;
        Self::ai_run_test(provider.as_ref())
    }

    pub fn ai_run_test(provider: &dyn AiProvider) -> Result<AiTestReport> {
        let answer = provider.complete(&ai::test_request())?;
        if answer.json.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Err(EngineError::AiInvalidResponse(format!("unexpected answer: {}", answer.json)));
        }
        Ok(AiTestReport { model: answer.model })
    }

    // ---- roots -------------------------------------------------------------------------

    pub fn roots(&mut self) -> Result<Vec<LibraryRoot>> {
        // A root that was set offline because its folder turned up empty while the index
        // holds projects for it (a mount point without its share) stays offline while that
        // is so. The folder can be listed, but that is not the library being back; a rescan
        // by the user, or the folder holding something again, is.
        let index = &self.index;
        self.roots.refresh_status(|r| holds_offline(index, r))?;
        for r in self.roots.list().to_vec() {
            self.index.mark_root_offline(&r.id, r.status == RootStatus::Offline)?;
        }
        Ok(self.roots.list().to_vec())
    }

    /// The polled roots that are offline, with their folders. `poll_due` passes over an
    /// offline root, and nothing else looks at it again while the window does not ask for
    /// the roots: the poll timer asks these folders itself (without the engine, a share that
    /// is away can take long to say so) and reports the ones that answer to
    /// `recheck_offline_polled`.
    pub fn offline_polled_roots(&self) -> Vec<(String, PathBuf)> {
        self.roots
            .list()
            .iter()
            .filter(|r| r.mode == SyncMode::Poll && r.status == RootStatus::Offline)
            .map(|r| (r.id.clone(), r.path.clone()))
            .collect()
    }

    /// Reads the status of the given roots again, as far as they are polled and offline, and
    /// returns the ones that are online now; their projects lose the offline mark and the
    /// next `poll_due` names them when their interval has passed. A root that is held offline
    /// (an empty folder where projects are known) stays offline here as in `roots`.
    pub fn recheck_offline_polled(&mut self, ids: &[String]) -> Result<Vec<String>> {
        let asked = |r: &LibraryRoot| r.mode == SyncMode::Poll && r.status == RootStatus::Offline && ids.contains(&r.id);
        let away: Vec<String> = self.roots.list().iter().filter(|r| asked(r)).map(|r| r.id.clone()).collect();
        if away.is_empty() {
            return Ok(Vec::new());
        }
        let index = &self.index;
        self.roots.refresh_status_of(asked, |r| holds_offline(index, r))?;
        let mut back = Vec::new();
        for id in away {
            if self.roots.get(&id).is_some_and(|r| r.status == RootStatus::Online) {
                self.index.mark_root_offline(&id, false)?;
                back.push(id);
            }
        }
        Ok(back)
    }

    pub fn root(&self, id: &str) -> Result<LibraryRoot> {
        self.roots.get(id).cloned().ok_or_else(|| EngineError::RootNotFound(id.to_string()))
    }

    pub fn add_root(&mut self, path: &Path, mode: SyncMode) -> Result<LibraryRoot> {
        self.roots.add(path, mode)
    }

    pub fn remove_root(&mut self, id: &str) -> Result<LibraryRoot> {
        let root = self.roots.remove(id)?;
        self.index.remove_root(id)?;
        self.watch_errors.remove(id);
        Ok(root)
    }

    pub fn set_root_mode(&mut self, id: &str, mode: SyncMode, poll_interval_secs: Option<u64>) -> Result<LibraryRoot> {
        // "cannot be watched" belongs to the watcher of the old mode; a new one says so again.
        // A call that leaves the mode as it is (another poll interval) changes no watcher.
        let stays = self.roots.get(id).is_some_and(|r| r.mode == mode);
        let note = if stays { None } else { self.watch_errors.remove(id) };
        self.roots.update(id, |r| {
            if note.is_some() && r.last_error == note {
                r.clear_problem();
            }
            r.mode = mode;
            if let Some(s) = poll_interval_secs {
                r.poll_interval_secs = s.max(30);
            }
        })
    }

    /// Roots in poll mode whose interval has elapsed since the last scan (LIB-4). The shell
    /// calls this on a timer and scans what comes back.
    pub fn poll_due(&self, now: OffsetDateTime) -> Vec<String> {
        self.roots
            .list()
            .iter()
            .filter(|r| r.mode == SyncMode::Poll && r.status != RootStatus::Offline)
            .filter(|r| match r.last_scan_at {
                None => true,
                Some(last) => now - last >= Duration::from_secs(r.poll_interval_secs.max(30)),
            })
            .map(|r| r.id.clone())
            .collect()
    }

    // ---- scanning ---------------------------------------------------------------------

    /// Full scan of one root; replaces its index rows. A missing directory marks the root
    /// offline and keeps the index as it was.
    pub fn scan_root(&mut self, id: &str, progress: impl FnMut(ScanProgress)) -> Result<ScanReport> {
        self.scan_root_as(id, "manual", progress)
    }

    /// The scan of a polled root that came due (`poll_due`). Its own entry point so the
    /// timer cannot pass for the user: a scan the app runs by itself keeps the projects of a
    /// root folder that turns up empty (a share that is not connected), and the root's status
    /// says what set the scan off.
    pub fn poll_root(&mut self, id: &str) -> Result<ScanReport> {
        self.scan_root_as(id, "poll", |_| {})
    }

    /// Like `scan_root`, recording what triggered the scan in the root's status (LIB-6).
    pub fn scan_root_as(&mut self, id: &str, trigger: &str, progress: impl FnMut(ScanProgress)) -> Result<ScanReport> {
        let job = self.scan_job(id, trigger)?;
        let walk = job.walk(progress);
        self.apply_scan(job, walk)
    }

    /// Phase 1 of a scan that reads the disk without the engine (see [`ScanJob`]).
    pub fn scan_job(&self, id: &str, trigger: &str) -> Result<ScanJob> {
        Ok(ScanJob {
            root: self.root(id)?,
            opts: self.scan_opts.clone(),
            trigger: trigger.to_string(),
            revision: self.index.revision(),
            started: Instant::now(),
        })
    }

    /// Phase 3, after [`ScanJob::walk`]: puts what the walk found into the index. If the
    /// index or the scan settings changed while the disk was read (an edit, a rename, an
    /// import, another scan), the walk may be older than what the index holds; the root is
    /// then read once more under the lock instead of overwriting newer rows.
    pub fn finish_scan(&mut self, job: ScanJob, walk: ScanWalk) -> Result<ScanReport> {
        if self.scan_overtaken(&job) {
            tracing::debug!("scan of {}: the index changed during the walk, reading again", job.root.id);
            return self.scan_root_as(&job.root.id, &job.trigger, |_| {});
        }
        self.apply_scan(job, walk)
    }

    /// Whether the walk of `job` may be older than what the engine holds now: project rows
    /// or the scan settings were written since, or the root was found offline meanwhile (a
    /// walk across a drive that dropped out is a part of the root, not the root).
    pub fn scan_overtaken(&self, job: &ScanJob) -> bool {
        let went_offline =
            job.root.status != RootStatus::Offline && self.roots.get(&job.root.id).is_some_and(|r| r.status == RootStatus::Offline);
        job.revision != self.index.revision() || job.opts != self.scan_opts || went_offline
    }

    /// Marks a root offline and keeps its projects (LIB-5).
    fn keep_offline(&mut self, id: &str, path: PathBuf, kind: RootProblem, message: String) -> EngineError {
        let marked = self
            .roots
            .update(id, |r| {
                r.status = RootStatus::Offline;
                r.set_problem(Some(kind), message);
            })
            .and_then(|_| self.index.mark_root_offline(id, true));
        match marked {
            Ok(()) => EngineError::RootOffline(path),
            Err(e) => e,
        }
    }

    fn apply_scan(&mut self, job: ScanJob, walk: ScanWalk) -> Result<ScanReport> {
        // the root may have been removed while the disk was read
        let root = self.root(&job.root.id)?;
        let (id, started) = (root.id.as_str(), job.started);
        let mut outcome = match walk.0 {
            Ok(o) => o,
            Err(EngineError::RootOffline(p)) => {
                let message = format!("folder not reachable: {}", p.display());
                return Err(self.keep_offline(id, p, RootProblem::Unreachable, message));
            }
            Err(e) => {
                self.roots.update(id, |r| r.set_problem(None, e.to_string()))?;
                return Err(e);
            }
        };
        // The root went away while it was read (a drive unplugged, a share dropped): what the
        // walk still found is a part of it, and replacing the rows with that would delete
        // the rest (LIB-5).
        if !root.path.is_dir() {
            let message = format!("folder not reachable: {}", root.path.display());
            return Err(self.keep_offline(id, root.path.clone(), RootProblem::Unreachable, message));
        }
        // A share that is not mounted leaves its mount point behind: a folder that exists and
        // is empty. No scan the app runs by itself takes that for "every project was deleted":
        // not the ones at start or after a missing folder, and not the ones a watcher or the
        // poll timer sets off either (a watcher can outlive the share it was started on and
        // report from there). The projects stay until the user rescans, which says so.
        let automatic = job.trigger != "manual";
        if automatic && outcome.projects.is_empty() && self.index.count(Some(id))?.0 > 0 && dir_is_empty(&root.path) {
            let message = format!(
                "folder is empty: {} (a share that is not connected?); rescan it if the projects are gone",
                root.path.display()
            );
            return Err(self.keep_offline(id, root.path.clone(), RootProblem::Empty, message));
        }
        // A folder that may still be a download bundle (its `files/` could not be listed)
        // keeps the project the index has there, and with it what lies below: a folder
        // inside that looks like a project of its own while `files/` is out of reach is one
        // of that project's folders, not a second project over the same files.
        let held: Vec<String> = outcome
            .undecided
            .iter()
            .filter(|rel| matches!(self.index.project(&Project::make_id(id, rel)), Ok(Some(_))))
            .cloned()
            .collect();
        if !held.is_empty() {
            // what the walk counted for a project that is not written does not count
            let mut left_out = 0;
            outcome.projects.retain(|p| {
                let below = held.iter().any(|h| lies_below(&p.rel_path, h));
                if below {
                    left_out += p.files.len() as u32;
                }
                !below
            });
            outcome.files = outcome.files.saturating_sub(left_out);
        }
        // A project that was found but read in part keeps what the index knows of the rest.
        if !outcome.unread.is_empty() || !outcome.sidecars_unread.is_empty() {
            let mut projects = std::mem::take(&mut outcome.projects);
            for p in &mut projects {
                let carried = self.carry_over_unread(p, &outcome, &[])?;
                outcome.files += carried;
            }
            outcome.projects = projects;
        }
        for p in &mut outcome.projects {
            p.favorite = self.collections.is_favorite(&p.id);
        }
        // packed projects: the archive's entries become the project's files (LIB-9)
        let mut packed_notes = Vec::new();
        for p in outcome.projects.iter_mut().filter(|p| p.packed.is_some()) {
            let dir = if p.rel_path.is_empty() {
                root.path.clone()
            } else {
                root.path.join(&p.rel_path)
            };
            let (files_before, warnings_before) = (p.files.len(), p.warnings.len());
            self.expand_packed(p, &dir);
            outcome.files += (p.files.len() - files_before) as u32;
            packed_notes.extend(p.warnings[warnings_before..].iter().map(|w| format!("{}: {w}", p.rel_path)));
        }
        outcome.warnings.extend(packed_notes);
        // What the walk could not read is not gone (rule 3): the rows below a folder whose
        // listing failed stay as they are, everything else is replaced (#115). A row below a
        // project this scan found is not one of them: that folder is the found project's
        // now (a model was put next to it), and two rows over the same files would break
        // the rule that projects do not nest.
        let kept = self.index.rebuild_root_keeping(id, &outcome.projects, |rel| {
            (outcome.left_unread(rel) || held.iter().any(|h| h == rel)) && !outcome.projects.iter().any(|p| lies_below(rel, &p.rel_path))
        })?;
        if kept > 0 {
            tracing::warn!("scan of {id}: {kept} project(s) kept, their folders could not be read");
            outcome
                .warnings
                .push(format!("{kept} project(s) kept as they were: their folders could not be read"));
        }
        let summary = ScanSummary {
            projects: outcome.projects.len() as u32,
            files: outcome.files,
            ignored: outcome.ignored,
            warnings: outcome.warnings.iter().take(50).cloned().collect(),
            warning_count: outcome.warnings.len() as u32,
            millis: started.elapsed().as_millis() as u64,
            trigger: job.trigger,
        };
        self.index.mark_root_scanned(id)?;
        // a good scan ends every sync problem but one: a folder nothing watches is still that
        let watch_error = self.watch_errors.get(id).cloned();
        self.roots.update(id, |r| {
            r.status = RootStatus::Online;
            r.last_scan_at = Some(OffsetDateTime::now_utc());
            r.last_scan = Some(summary);
            match watch_error {
                Some(m) => r.set_problem(Some(RootProblem::NotWatched), m),
                None => r.clear_problem(),
            }
        })?;
        Ok(ScanReport {
            root_id: id.to_string(),
            projects: outcome.projects.len() as u32,
            files: outcome.files,
            ignored: outcome.ignored,
            warnings: outcome.warnings,
            millis: started.elapsed().as_millis(),
        })
    }

    /// What a read could not see of a project it did find is not gone (rule 3, #115): the
    /// files at or below a path that could not be read, and the metadata of a `project.yaml`
    /// that could not be opened, are taken from the index row as it was. The row would
    /// otherwise be replaced by the part that was readable. Returns how many files were
    /// carried over.
    ///
    /// `gone` names files (relative to the project) the app itself has just taken out of the
    /// folder, by a delete or a move: those are not carried over even where the read could
    /// not see them, since the app knows they are gone.
    fn carry_over_unread(&self, p: &mut Project, out: &scan::ScanOutcome, gone: &[String]) -> Result<u32> {
        if out.read_in_full(&p.rel_path) {
            return Ok(0);
        }
        let Some(old) = self.index.project(&p.id)? else {
            return Ok(0);
        };
        let sidecar_unread = out.sidecars_unread.iter().any(|rel| rel == &p.rel_path);
        if sidecar_unread {
            // the state stays "could not be read": that is what is true of the file now
            p.title = old.title;
            p.creator = old.creator;
            p.license = old.license;
            p.source_url = old.source_url;
            p.description = old.description;
            p.tags = old.tags;
            p.material = old.material;
            p.supports_required = old.supports_required;
            p.thumbnail = old.thumbnail;
            p.packed = old.packed;
            p.warnings
                .push("title, tags and the other fields are shown as they were read last".to_string());
        }
        let prefix = if p.rel_path.is_empty() {
            String::new()
        } else {
            format!("{}/", p.rel_path)
        };
        // the entries of a packed archive are added from the archive, not carried over
        let in_archive = p.packed.as_ref().map(|rel| format!("{rel}/"));
        // the saved preview is indexed through the sidecar that names it
        let preview = p.thumbnail.as_deref().map(|t| t.trim().trim_start_matches("./").to_string());
        let mut carried = 0;
        for f in old.files {
            // only what the read of this project missed: an error elsewhere in the root does
            // not bring back a file this project's own listing no longer shows
            let unread = out.left_unread_in(&p.rel_path, &format!("{prefix}{}", f.rel_path))
                || (sidecar_unread && preview.as_deref() == Some(f.rel_path.as_str()));
            let entry = in_archive.as_deref().is_some_and(|a| f.rel_path.starts_with(a));
            if !unread || entry || gone.contains(&f.rel_path) || p.files.iter().any(|n| n.rel_path == f.rel_path) {
                continue;
            }
            p.total_bytes += f.size;
            p.modified = p.modified.max(f.modified);
            p.files.push(f);
            carried += 1;
        }
        if carried > 0 {
            p.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
            p.model_count = p.files.iter().filter(|f| f.kind == FileKind::Model).count() as u32;
            if p.slicer.is_none() {
                p.slicer = p.files.iter().find_map(|f| f.slicer.clone());
            }
            p.warnings
                .push(format!("{carried} file(s) could not be read and are listed as they were seen last"));
        }
        Ok(carried)
    }

    /// Roots to read again when the app starts (LIB-3). A watcher only sees what happens
    /// while it runs, so what was moved, renamed or deleted while the app was closed stays in
    /// the index until something else triggers a scan. Polled roots come due on their own
    /// (`poll_due`), and a manual root is scanned when the user says so.
    ///
    /// A root the index has never read comes with them, whatever its mode: the index was
    /// made again (damaged, deleted, a schema that started over) or the scan that should have
    /// filled it did not finish, and a library that stays empty until the user finds "Rescan"
    /// would look like their projects are gone (#135). The index itself knows which roots
    /// those are (`Index::mark_root_scanned`), so a start that was cut short, or a root that
    /// was out of reach then, is made up for at the next one.
    pub fn roots_to_catch_up(&self) -> Vec<String> {
        self.roots
            .list()
            .iter()
            .filter(|r| r.mode == SyncMode::Watch || !self.index.root_scanned(&r.id).unwrap_or(true))
            .map(|r| r.id.clone())
            .collect()
    }

    /// Every root in watch mode with its folder. The shell looks at the folders itself,
    /// without the engine lock: a share that hangs must not hold up the window.
    pub fn watched_roots(&self) -> Vec<(String, PathBuf)> {
        self.roots
            .list()
            .iter()
            .filter(|r| r.mode == SyncMode::Watch)
            .map(|r| (r.id.clone(), r.path.clone()))
            .collect()
    }

    /// The root to read again because the index names something that is gone from disk:
    /// the folder of `project_id`, or with `rel` one of its indexed files (for a packed
    /// project, its archive). That is a library changed outside the app that no watcher or
    /// poll has reported yet. `None` when all is in place, for a project the index does not
    /// know, and for an offline root: its projects stay as they are (LIB-5).
    pub fn stale_root(&self, project_id: &str, rel: Option<&str>) -> Option<String> {
        let p = self.index.project(project_id).ok()??;
        let root = self.roots.get(&p.root_id)?;
        if p.offline || !root.path.is_dir() {
            return None;
        }
        let dir = self.project_dir(&p).ok()?;
        let gone = match rel {
            None => !dir.is_dir(),
            Some(rel) => {
                p.files.iter().any(|f| f.rel_path == rel)
                    && !match located_in(&p, &dir, rel) {
                        Located::Disk(path) => path.is_file(),
                        Located::Packed { archive, .. } => archive.is_file(),
                    }
            }
        };
        gone.then(|| root.id.clone())
    }

    /// The root of an indexed project, if that root is reachable. For an access that failed
    /// on something `stale_root` cannot see without opening files: an entry that is gone
    /// from a packed project's archive.
    pub fn online_root_of(&self, project_id: &str) -> Option<String> {
        let p = self.index.project(project_id).ok()??;
        let root = self.roots.get(&p.root_id)?;
        (!p.offline && root.path.is_dir()).then(|| root.id.clone())
    }

    /// Whether the index lists `rel` as a file of the project.
    pub fn has_file(&self, project_id: &str, rel: &str) -> bool {
        matches!(self.index.project(project_id), Ok(Some(p)) if p.files.iter().any(|f| f.rel_path == rel))
    }

    /// Reacts to watcher events. Coarse but correct for now: any change under a root
    /// re-scans that root. Fine up to tens of thousands of files (a scan is sub-second
    /// per few thousand projects); project-level rescans are an optimization for later.
    pub fn rescan_for_event(&mut self, ev: &WatchEvent) -> Result<ScanReport> {
        self.scan_root_as(&ev.root_id, "watch", |_| {})
    }

    /// Records a sync problem the shell noticed (e.g. the watcher could not start on a share).
    pub fn set_root_error(&mut self, id: &str, message: &str) -> Result<LibraryRoot> {
        self.roots.update(id, |r| r.set_problem(None, message.to_string()))
    }

    /// Records that a root in watch mode cannot be watched (`Some`, with the note to show),
    /// or that it is watched now (`None`). Unlike the other sync problems this one outlives a
    /// good scan: the catch-up that follows a failed watcher start would otherwise erase the
    /// only lasting sign that changes in the folder are not picked up. It ends when a
    /// watcher starts, the mode changes or the root is removed.
    pub fn set_watch_error(&mut self, id: &str, message: Option<&str>) -> Result<LibraryRoot> {
        let before = match message {
            Some(m) => self.watch_errors.insert(id.to_string(), m.to_string()),
            None => self.watch_errors.remove(id),
        };
        // nothing to take back: every watcher that starts says "no error", and that is no
        // reason to write roots.json again
        if message.is_none() && before.is_none() {
            return self.root(id);
        }
        self.roots.update(id, |r| match message {
            Some(m) => r.set_problem(Some(RootProblem::NotWatched), m.to_string()),
            // only the note itself is taken back: another problem recorded since stays
            None => {
                if before.is_some() && r.last_error == before {
                    r.clear_problem();
                }
            }
        })
    }

    // ---- reading ----------------------------------------------------------------------

    pub fn list_projects(&self, q: &ListQuery) -> Result<Vec<ProjectSummary>> {
        match &q.collection_id {
            Some(cid) => {
                let members = self.collections.collection(cid)?.projects.clone();
                self.index.list(q, Some(&members))
            }
            None => self.index.list(q, None),
        }
    }

    /// Evaluates a smart collection's saved query (with the caller's sort/paging on top).
    pub fn list_smart_collection(&self, id: &str, overrides: Option<&ListQuery>) -> Result<Vec<ProjectSummary>> {
        let mut q = self.collections.smart_collection(id)?.query.clone();
        if let Some(o) = overrides {
            q.sort = o.sort;
            q.limit = o.limit;
            q.offset = o.offset;
            if o.text.is_some() {
                q.text = o.text.clone();
            }
        }
        self.index.list(&q, None)
    }

    pub fn get_project(&self, id: &str) -> Result<Project> {
        let mut p = self
            .index
            .project(id)?
            .ok_or_else(|| EngineError::ProjectNotFound(id.to_string()))?;
        if !p.offline {
            if let Ok(Some((sc, stamp))) = sidecar::read(&self.project_dir(&p)?) {
                p.sidecar_stamp = Some(stamp);
                p.notes = sc.printing.notes;
            }
        }
        Ok(p)
    }

    /// Reads one project anew from its folder, into the index too, and returns it as it is
    /// on disk now. `get_project` answers from the index and takes only the stamp and the
    /// notes from the file: where nothing has scanned since another program wrote
    /// `project.yaml` (a manual root, a poll that is not due), that is the old metadata with
    /// the new stamp, and a save from there would pass the stamp check and write the old
    /// values back. "Reload" after a conflict asks here.
    pub fn reload_project(&mut self, id: &str) -> Result<Project> {
        let p = self.online_project(id)?;
        let dir = self.project_dir(&p)?;
        self.reindex_dir(&p.root_id, &dir)
    }

    pub fn facets(&self, root_id: Option<&str>) -> Result<Facets> {
        self.index.facets(root_id)
    }

    pub fn tag_counts(&self, root_id: Option<&str>) -> Result<Vec<TagCount>> {
        self.index.tag_counts(root_id)
    }

    pub fn folder_tree(&self, root_id: &str) -> Result<Vec<FolderNode>> {
        self.index.folder_tree(root_id)
    }

    pub fn count(&self, root_id: Option<&str>) -> Result<(u32, u64)> {
        self.index.count(root_id)
    }

    pub fn favorite_count(&self) -> Result<u32> {
        self.index.favorite_count()
    }

    pub fn project_dir(&self, p: &Project) -> Result<PathBuf> {
        let root = self.root(&p.root_id)?;
        Ok(if p.rel_path.is_empty() {
            root.path
        } else {
            root.path.join(&p.rel_path)
        })
    }

    fn online_project(&self, id: &str) -> Result<Project> {
        let p = self
            .index
            .project(id)?
            .ok_or_else(|| EngineError::ProjectNotFound(id.to_string()))?;
        if p.offline {
            return Err(EngineError::RootOffline(self.root(&p.root_id)?.path));
        }
        Ok(p)
    }

    /// Absolute path of a folder inside a root (a tree node, the inbox, a project). Refuses
    /// anything that escapes the root and anything that does not exist.
    pub fn resolve_dir(&self, root_id: &str, rel: &str) -> Result<PathBuf> {
        let root = self.root(root_id)?;
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_) | Component::RootDir))
        {
            return Err(EngineError::NotAllowed(format!("path escapes the root: {rel}")));
        }
        let full = if rel.is_empty() {
            root.path.clone()
        } else {
            root.path.join(rel_path)
        };
        if !full.is_dir() {
            return Err(EngineError::Io {
                path: full,
                source: std::io::Error::new(std::io::ErrorKind::NotFound, "folder not found"),
            });
        }
        Ok(full)
    }

    /// The 3MF files of a project (relative and absolute path), for listing the pictures
    /// stored inside them off the caller's thread. Empty while the root is offline. Only
    /// files on disk: a 3MF inside a packed archive (LIB-9) has no path of its own.
    pub fn threemf_files(&self, project_id: &str) -> Result<Vec<(String, PathBuf)>> {
        let p = self
            .index
            .project(project_id)?
            .ok_or_else(|| EngineError::ProjectNotFound(project_id.to_string()))?;
        if p.offline {
            return Ok(Vec::new());
        }
        let dir = self.project_dir(&p)?;
        Ok(p.files
            .iter()
            .filter(|f| f.kind == FileKind::Model && f.rel_path.to_ascii_lowercase().ends_with(".3mf"))
            .filter_map(|f| match located_in(&p, &dir, &f.rel_path) {
                Located::Disk(path) => Some((f.rel_path.clone(), path)),
                Located::Packed { .. } => None,
            })
            .collect())
    }

    /// Absolute path of a file inside a project. Refuses anything that escapes the project,
    /// and files that only exist inside a packed archive (they have no path of their own).
    pub fn resolve_file(&self, project_id: &str, rel: &str) -> Result<PathBuf> {
        match self.locate(project_id, rel)? {
            Located::Disk(path) => Ok(path),
            Located::Packed { .. } => Err(EngineError::NotAllowed(format!(
                "{rel} is inside the packed archive; unpack the project first"
            ))),
        }
    }

    /// Where a project file lives: on disk, or as an entry of the project's packed archive
    /// (LIB-9). Refuses anything that escapes the project.
    pub fn locate(&self, project_id: &str, rel: &str) -> Result<Located> {
        let p = self
            .index
            .project(project_id)?
            .ok_or_else(|| EngineError::ProjectNotFound(project_id.to_string()))?;
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_) | Component::RootDir))
        {
            return Err(EngineError::ProjectNotFound(format!("{project_id}/{rel}")));
        }
        let dir = self.project_dir(&p)?;
        let located = located_in(&p, &dir, rel);
        let on_disk = match &located {
            Located::Disk(path) => path,
            Located::Packed { archive, .. } => archive,
        };
        if !on_disk.is_file() {
            return Err(EngineError::Io {
                path: on_disk.clone(),
                source: std::io::Error::new(std::io::ErrorKind::NotFound, "file not found"),
            });
        }
        Ok(located)
    }

    /// Where copies of packed entries go when another program has to open one.
    pub fn opened_cache_dir(&self) -> PathBuf {
        self.data_dir.join(OPENED_DIR)
    }

    /// Adds the entries of a packed project's archive to its files (LIB-9). The listing the
    /// index kept is reused while the archive has the same size and time, so a rescan does
    /// not open unchanged archives (which matters on shares and cloud folders).
    fn expand_packed(&self, p: &mut Project, dir: &Path) {
        let Some(rel) = p.packed.clone() else { return };
        let Some(archive) = p.files.iter().find(|f| f.rel_path == rel).cloned() else {
            return;
        };
        let cached = self
            .index
            .packed_listing(&p.id, &rel)
            .ok()
            .flatten()
            .filter(|(size, modified, entries)| {
                *size == archive.size && *modified == Index::stamp(&archive.modified) && !entries.is_empty()
            });
        let (entries, unreadable) = match cached {
            // the listing is remembered, and with it what it said about entries that cannot
            // be read: the archive is unchanged, so they still cannot
            Some((_, _, entries)) => {
                let mut notes = self.index.warnings_of(&p.id).unwrap_or_default();
                notes.retain(|w| w.starts_with(packed::UNREADABLE_NOTE));
                (entries, notes)
            }
            None => match packed::list_entries(&dir.join(&rel)) {
                Ok(list) => (
                    packed::as_files(&rel, archive.modified, &list),
                    list.iter().filter_map(|e| e.unreadable_note()).collect(),
                ),
                Err(e) => {
                    p.warnings.push(format!("packed archive {rel} could not be read: {e}"));
                    return;
                }
            },
        };
        p.warnings.extend(unreadable);
        p.files.extend(entries);
        p.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        p.files.dedup_by(|a, b| a.rel_path == b.rel_path);
        p.model_count = p.files.iter().filter(|f| f.kind == FileKind::Model).count() as u32;
    }

    // ---- favorites --------------------------------------------------------------------

    pub fn set_favorite(&mut self, project_id: &str, favorite: bool) -> Result<Project> {
        let _ = self
            .index
            .project(project_id)?
            .ok_or_else(|| EngineError::ProjectNotFound(project_id.to_string()))?;
        self.collections.set_favorite(project_id, favorite)?;
        self.index.set_favorite(project_id, favorite)?;
        self.get_project(project_id)
    }

    // ---- collections ------------------------------------------------------------------

    pub fn collections(&self) -> Vec<Collection> {
        self.collections.collections().to_vec()
    }
    pub fn create_collection(&mut self, name: &str) -> Result<Collection> {
        self.collections.create_collection(name)
    }
    pub fn rename_collection(&mut self, id: &str, name: &str) -> Result<Collection> {
        self.collections.rename_collection(id, name)
    }
    pub fn delete_collection(&mut self, id: &str) -> Result<()> {
        self.collections.delete_collection(id)
    }
    pub fn add_to_collection(&mut self, id: &str, project_ids: &[String]) -> Result<Collection> {
        self.collections.add_to_collection(id, project_ids)
    }
    pub fn remove_from_collection(&mut self, id: &str, project_ids: &[String]) -> Result<Collection> {
        self.collections.remove_from_collection(id, project_ids)
    }
    pub fn reorder_collection(&mut self, id: &str, order: &[String]) -> Result<Collection> {
        self.collections.reorder_collection(id, order)
    }
    pub fn smart_collections(&self) -> Vec<SmartCollection> {
        self.collections.smart_collections().to_vec()
    }
    pub fn create_smart_collection(&mut self, name: &str, query: ListQuery) -> Result<SmartCollection> {
        self.collections.create_smart_collection(name, query)
    }
    pub fn update_smart_collection(&mut self, id: &str, name: Option<&str>, query: Option<ListQuery>) -> Result<SmartCollection> {
        self.collections.update_smart_collection(id, name, query)
    }
    pub fn delete_smart_collection(&mut self, id: &str) -> Result<()> {
        self.collections.delete_smart_collection(id)
    }

    // ---- import and inbox -------------------------------------------------------------

    /// Staging step: proposes an action per dropped path. Writes nothing.
    pub fn analyze_import(&self, paths: &[PathBuf]) -> Vec<ImportItem> {
        import::analyze(paths)
    }

    /// Runs a confirmed import into a root and rescans that root afterwards.
    pub fn execute_import(&mut self, req: &ImportRequest, mut progress: impl FnMut(ImportProgress)) -> Result<ImportReport> {
        let plan = self.plan_import(req)?;
        let report = plan.run(req, &mut progress)?;
        self.finish_import(req, report, progress)
    }

    /// Phase 1 of an import: resolves the root. What comes back runs without the engine.
    pub fn plan_import(&self, req: &ImportRequest) -> Result<ImportPlan> {
        let root = self.root(&req.root_id)?;
        Ok(ImportPlan {
            root_path: root.path,
            deleter: self.deleter.clone(),
            scan_opts: self.scan_opts.clone(),
        })
    }

    /// Phase 3 of an import, after [`ImportPlan::run`]: rescans the root so the new projects
    /// are indexed, then applies hints and model pages to their fresh sidecars.
    pub fn finish_import(
        &mut self,
        req: &ImportRequest,
        mut report: ImportReport,
        mut progress: impl FnMut(ImportProgress),
    ) -> Result<ImportReport> {
        self.scan_root_as(&req.root_id, "import", |_| {})?;
        if req.apply_hints || req.fetch_pages {
            self.enrich_imported(&req.root_id, req, &mut report, &mut progress);
        }
        Ok(report)
    }

    /// Fills the fresh project.yaml of every project an import created: from the hints the
    /// extracted files carry and, on request and with the setting on, from the model page.
    /// Nothing is overwritten: a project that already came with a sidecar is left alone.
    fn enrich_imported(
        &mut self,
        root_id: &str,
        req: &ImportRequest,
        report: &mut ImportReport,
        progress: &mut impl FnMut(ImportProgress),
    ) {
        let fetch = req.fetch_pages && self.settings.get().network.fetch_model_pages;
        if req.fetch_pages && !fetch {
            report
                .warnings
                .push("model pages were not read: loading model pages is off in settings".into());
        }
        let total = report.projects.len() as u32;
        let mut last_request: Option<std::time::Instant> = None;
        for (i, rel) in report.projects.clone().iter().enumerate() {
            progress(ImportProgress {
                index: i as u32,
                total,
                name: rel.clone(),
                phase: "metadata".into(),
            });
            let id = Project::make_id(root_id, rel);
            let h = match self.project_hints(&id) {
                Ok(h) => h,
                Err(e) => {
                    report.warnings.push(format!("{rel}: {e}"));
                    continue;
                }
            };
            let mut upd = UpdateMetadata::default();
            let mut page_url = None;
            if fetch {
                if let Ok(Some(url)) = self.model_page_url(&id) {
                    if self.page_override.is_none() && !self.page_cache.contains_key(&url) {
                        if let Some(t) = last_request {
                            let since = t.elapsed();
                            if since < std::time::Duration::from_secs(1) {
                                std::thread::sleep(std::time::Duration::from_secs(1) - since);
                            }
                        }
                        last_request = Some(std::time::Instant::now());
                    }
                    match self.load_page(&url) {
                        Ok((parsed, _)) => {
                            report.pages_read += 1;
                            upd.title = parsed.title.clone();
                            upd.creator = parsed.creator.clone();
                            upd.license = parsed.license.clone();
                            upd.description = parsed.description.clone();
                            if !parsed.tags.is_empty() {
                                upd.tags = Some(parsed.tags.clone());
                            }
                            page_url = Some(url);
                        }
                        Err(e) => report.warnings.push(format!("{rel}: {e}")),
                    }
                }
            }
            if req.apply_hints {
                if upd.creator.is_none() {
                    upd.creator = h.creator.first().filter(|x| x.confidence >= 55).map(|x| x.value.clone());
                }
                if upd.license.is_none() {
                    upd.license = h.license.first().map(|x| x.value.clone());
                }
                if page_url.is_none() {
                    page_url = h.source_url.first().map(|x| x.value.clone());
                }
            }
            upd.source_url = page_url;
            if upd.title.is_none()
                && upd.creator.is_none()
                && upd.license.is_none()
                && upd.source_url.is_none()
                && upd.description.is_none()
                && upd.tags.is_none()
            {
                continue;
            }
            // a sidecar that arrived inside the archive wins; expected_stamp None means "none yet".
            // A packed project's project.yaml was written by this import, so it is ours to fill.
            if report.packed.contains(rel) {
                upd.expected_stamp = self.get_project(&id).ok().and_then(|p| p.sidecar_stamp);
            }
            match self.update_metadata(&id, upd) {
                Ok(_) => report.metadata_written += 1,
                Err(EngineError::SidecarConflict) => report
                    .warnings
                    .push(format!("{rel}: project.yaml came with the files and was kept")),
                Err(e) => report.warnings.push(format!("{rel}: {e}")),
            }
        }
    }

    pub fn list_inbox(&self, root_id: &str) -> Result<Vec<InboxFile>> {
        let root = self.root(root_id)?;
        if root.status == RootStatus::Offline {
            return Ok(Vec::new());
        }
        import::list_inbox(&root.path)
    }

    /// Moves inbox files into a new project directory and returns the indexed project.
    pub fn promote_inbox(&mut self, root_id: &str, files: &[String], name: &str) -> Result<Project> {
        let root = self.root(root_id)?;
        let dir = import::promote_inbox(&root.path, files, name)?;
        self.reindex_dir(root_id, &dir)
    }

    /// Turns each listed inbox file into its own project; failures are reported per file.
    pub fn promote_inbox_each(&mut self, root_id: &str, items: &[PromoteItem]) -> Result<PromoteReport> {
        self.root(root_id)?;
        let mut report = PromoteReport::default();
        for it in items {
            match self.promote_inbox(root_id, std::slice::from_ref(&it.file), &it.name) {
                Ok(p) => report.created.push(p),
                Err(e) => report.failed.push(PromoteFailure {
                    file: it.file.clone(),
                    message: e.to_string(),
                }),
            }
        }
        Ok(report)
    }

    pub fn delete_inbox_file(&mut self, root_id: &str, name: &str) -> Result<()> {
        let root = self.root(root_id)?;
        if Path::new(name).components().count() != 1 {
            return Err(EngineError::InvalidName(name.to_string()));
        }
        let path = root.path.join(import::INBOX_DIR).join(name);
        if !path.is_file() {
            return Err(EngineError::Io {
                path,
                source: std::io::Error::new(std::io::ErrorKind::NotFound, "not in the inbox"),
            });
        }
        (self.deleter)(&path).map_err(|e| EngineError::Io { path, source: e })
    }

    // ---- thumbnails -------------------------------------------------------------------

    pub fn thumb_queue(&self, limit: u32) -> Result<Vec<ThumbJob>> {
        self.index.thumb_queue(limit)
    }

    pub fn thumb_stats(&self) -> Result<ThumbStats> {
        self.index.thumb_stats()
    }

    /// Absolute path of a cached thumbnail; the key is validated, never joined blindly. Looks
    /// in the app cache first, then in the owning project's `.cache/thumbs`.
    pub fn thumbnail_path(&self, key: &str) -> Result<PathBuf> {
        let path = thumbs::path_for(&self.data_dir, key)?;
        if path.is_file() {
            return Ok(path);
        }
        if let Some(pid) = self.index.project_of_thumb(key)? {
            if let Some(p) = self.index.project(&pid)? {
                let in_project = thumbs::project_cache_dir(&self.project_dir(&p)?).join(key);
                if in_project.is_file() {
                    return Ok(in_project);
                }
            }
        }
        Err(EngineError::Io {
            path,
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "thumbnail not found"),
        })
    }

    /// Directory a new preview for this project goes to, per the thumbnail location setting.
    fn thumb_dir_for(&self, project_id: &str) -> Result<PathBuf> {
        Ok(match self.thumb_location() {
            ThumbLocation::AppData => thumbs::cache_dir(&self.data_dir),
            ThumbLocation::Project => thumbs::project_cache_dir(&self.project_dir(&self.online_project(project_id)?)?),
        })
    }

    fn thumb_source_now(&self, project_id: &str) -> Result<ThumbSourceState> {
        self.index
            .thumb_source(project_id)?
            .ok_or_else(|| EngineError::ProjectNotFound(format!("{project_id} has no thumbnail source")))
    }

    /// Stores a PNG rendered by the frontend for the project's current source. Returns the key.
    pub fn store_thumbnail(&mut self, project_id: &str, png: &[u8]) -> Result<String> {
        let src = self.thumb_source_now(project_id)?;
        let key = thumbs::key_for(project_id, &src.rel_path);
        thumbs::write_in(&self.thumb_dir_for(project_id)?, &key, png)?;
        self.index.set_thumb(project_id, &src, Some(&key), None)?;
        Ok(key)
    }

    /// For `ThumbSource::Embedded`: pulls the preview out of the 3MF and caches it. Falls back
    /// to recording a failure (so the frontend can render instead) when the entry is unusable.
    pub fn store_embedded_thumbnail(&mut self, project_id: &str) -> Result<String> {
        let src = self.thumb_source_now(project_id)?;
        if src.source != ThumbSource::Embedded {
            return Err(EngineError::NotAllowed(format!(
                "{project_id}: thumbnail source is not an embedded preview"
            )));
        }
        let file = self.resolve_file(project_id, &src.rel_path)?;
        let info = threemf::inspect(&file)?;
        let entry = info
            .thumbnail_entry
            .ok_or_else(|| EngineError::NotAllowed(format!("{}: no embedded preview", src.rel_path)))?;
        let png = threemf::read_entry(&file, &entry)?;
        let key = thumbs::key_for(project_id, &src.rel_path);
        thumbs::write_in(&self.thumb_dir_for(project_id)?, &key, &png)?;
        self.index.set_thumb(project_id, &src, Some(&key), None)?;
        Ok(key)
    }

    /// Records that this source cannot be thumbnailed right now (parse error, no WebGL...).
    /// Not retried until the source file changes.
    pub fn thumbnail_failed(&mut self, project_id: &str, reason: &str) -> Result<()> {
        let src = self.thumb_source_now(project_id)?;
        self.index.set_thumb(project_id, &src, None, Some(reason))
    }

    /// Whether the project's source is still the file `job` was handed out for: same file,
    /// same size, same time.
    fn job_is_current(&self, job: &ThumbJob) -> Result<bool> {
        Ok(self
            .index
            .thumb_source(&job.project_id)?
            .is_some_and(|now| now.rel_path == job.rel_path && now.size == job.size && now.modified == job.modified))
    }

    /// `store_thumbnail` for a job of the queue (`thumbnail_queue`): the picture was made from
    /// the file as the job described it. `None`, and nothing stored, when the source has
    /// changed since or is another file now: the picture shows the old model, and recorded
    /// against the new size and time it would count as up to date and stay (#124). The
    /// project is still in the queue then, with a job for what is there now.
    pub fn store_thumbnail_of(&mut self, job: &ThumbJob, png: &[u8]) -> Result<Option<String>> {
        if !self.job_is_current(job)? {
            return Ok(None);
        }
        self.store_thumbnail(&job.project_id, png).map(Some)
    }

    /// `thumbnail_failed` for a job of the queue; `false`, and nothing recorded, when the
    /// source has changed since (see `store_thumbnail_of`): the new file may well render.
    pub fn thumbnail_failed_of(&mut self, job: &ThumbJob, reason: &str) -> Result<bool> {
        if !self.job_is_current(job)? {
            return Ok(false);
        }
        self.thumbnail_failed(&job.project_id, reason)?;
        Ok(true)
    }

    /// Drops one project's thumbnail (PNG in either location, or the recorded failure) so
    /// the queue renders it again, e.g. after a framing fix or for a source that failed once.
    /// The previews of its single files go with it.
    pub fn reset_thumbnail(&mut self, project_id: &str) -> Result<()> {
        let p = self
            .index
            .project(project_id)?
            .ok_or_else(|| EngineError::ProjectNotFound(project_id.to_string()))?;
        self.remove_thumb_files(&p)?;
        let keys = self.index.clear_file_thumbs(project_id)?;
        self.remove_cached_pngs(&p, &keys);
        self.index.clear_thumb(project_id)
    }

    // ---- previews of single model files (VIEW-8) -----------------------------------------

    /// The current previews of a project's model files. Records of files the project no
    /// longer has are dropped on the way, with their PNGs.
    pub fn file_thumbs(&mut self, project_id: &str) -> Result<Vec<FileThumb>> {
        let p = self
            .index
            .project(project_id)?
            .ok_or_else(|| EngineError::ProjectNotFound(project_id.to_string()))?;
        let gone = self.index.prune_file_thumbs(project_id)?;
        self.remove_cached_pngs(&p, &gone);
        self.index.file_thumbs(project_id)
    }

    fn model_file_now(&self, project_id: &str, rel: &str) -> Result<FileState> {
        self.index
            .model_file_state(project_id, rel)?
            .ok_or_else(|| EngineError::NotAllowed(format!("{rel} is not a model file of {project_id}")))
    }

    /// Writes one file's preview and records it; a PNG stored under an older name (the
    /// project was renamed since) is removed.
    fn put_file_thumb(&mut self, project_id: &str, rel: &str, state: &FileState, png: &[u8]) -> Result<String> {
        let key = thumbs::file_key_for(project_id, rel);
        let dir = self.thumb_dir_for(project_id)?;
        thumbs::write_in(&dir, &key, png)?;
        if let Some(old) = self.index.file_thumb_key(project_id, rel)?.filter(|old| old != &key) {
            if let Some(p) = self.index.project(project_id)? {
                self.remove_cached_pngs(&p, &[old]);
            }
        }
        self.index.set_file_thumb(project_id, rel, state, Some(&key), None)?;
        Ok(key)
    }

    /// Stores a PNG the frontend rendered for one model file. Returns the key.
    pub fn store_file_thumbnail(&mut self, project_id: &str, rel: &str, png: &[u8]) -> Result<String> {
        let state = self.model_file_now(project_id, rel)?;
        self.put_file_thumb(project_id, rel, &state, png)
    }

    /// For a 3MF with a picture inside: caches the slicer's rendering of the file. An error
    /// (no usable entry, a 3MF inside a packed archive) tells the frontend to render instead.
    pub fn store_embedded_file_thumbnail(&mut self, project_id: &str, rel: &str) -> Result<String> {
        let state = self.model_file_now(project_id, rel)?;
        let file = self.resolve_file(project_id, rel)?;
        let entry = threemf::inspect(&file)?
            .plate_entry
            .ok_or_else(|| EngineError::NotAllowed(format!("{rel}: no embedded preview")))?;
        let png = threemf::read_entry(&file, &entry)?;
        self.put_file_thumb(project_id, rel, &state, &png)
    }

    /// Records that this file cannot be rendered as it is; not retried until it changes.
    pub fn file_thumbnail_failed(&mut self, project_id: &str, rel: &str, reason: &str) -> Result<()> {
        let state = self.model_file_now(project_id, rel)?;
        self.index.set_file_thumb(project_id, rel, &state, None, Some(reason))
    }

    /// Removes cached PNGs by key from the app cache and from the project's own cache folder.
    fn remove_cached_pngs(&self, p: &Project, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let project_cache = self.project_dir(p).ok().map(|dir| (thumbs::project_cache_dir(&dir), dir));
        for key in keys {
            let _ = std::fs::remove_file(thumbs::cache_dir(&self.data_dir).join(key));
            if let Some((cache, _)) = &project_cache {
                let _ = std::fs::remove_file(cache.join(key));
            }
        }
        if let Some((cache, dir)) = project_cache {
            let _ = std::fs::remove_dir(&cache); // only when empty
            let _ = std::fs::remove_dir(dir.join(".cache"));
        }
    }

    /// Removes the cached PNG of a project from both locations (the index record stays).
    fn remove_thumb_files(&self, p: &Project) -> Result<()> {
        if let Some(key) = self.index.thumb_key(&p.id)? {
            let _ = std::fs::remove_file(thumbs::cache_dir(&self.data_dir).join(&key));
            if let Ok(dir) = self.project_dir(p) {
                let cache = thumbs::project_cache_dir(&dir);
                let _ = std::fs::remove_file(cache.join(&key));
                let _ = std::fs::remove_dir(&cache); // only when empty
                let _ = std::fs::remove_dir(dir.join(".cache"));
            }
        }
        Ok(())
    }

    /// VIEW-4: makes one of the project's images its preview (`thumbnail:` in project.yaml),
    /// or goes back to the automatic choice with `None`. The cached PNG is dropped so the
    /// queue produces the new one; a view capture is deleted when it is no longer referenced.
    pub fn set_thumbnail_image(&mut self, project_id: &str, rel: Option<&str>) -> Result<Project> {
        let current = self.online_project(project_id)?;
        let rel = rel.map(|r| r.trim().trim_start_matches("./").to_string()).filter(|r| !r.is_empty());
        if let Some(r) = &rel {
            if !current.files.iter().any(|f| &f.rel_path == r && f.kind == FileKind::Image) {
                return Err(EngineError::NotAllowed(format!("{r} is not an image of this project")));
            }
        }
        let dir = self.project_dir(&current)?;
        let p = self.write_sidecar_thumbnail(&current, rel.clone())?;
        Self::drop_app_previews(&dir, rel.as_deref())?;
        Ok(p)
    }

    /// VIEW-4: stores a PNG the viewer captured as `.meshkeep/preview.png` inside the project
    /// and points the sidecar at it. The file travels with the project; only this one file
    /// inside the app folder is ever indexed.
    pub fn set_view_thumbnail(&mut self, project_id: &str, png: &[u8]) -> Result<Project> {
        if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err(EngineError::NotAllowed("the view capture is not a PNG".into()));
        }
        let current = self.online_project(project_id)?;
        self.write_app_preview(&current, VIEW_PREVIEW_REL, png)
    }

    fn write_sidecar_thumbnail(&mut self, current: &Project, value: Option<String>) -> Result<Project> {
        let dir = self.project_dir(current)?;
        let (mut sc, stamp) = match sidecar::read(&dir)? {
            Some((sc, stamp)) => (sc, Some(stamp)),
            None => (Sidecar::default(), None),
        };
        sc.thumbnail = value;
        sidecar::write(&dir, &sc, stamp)?;
        self.remove_thumb_files(current)?;
        self.index.clear_thumb(&current.id)?;
        self.reindex_dir(&current.root_id, &dir)
    }

    /// Drops the whole cache (app data and project-side files of reachable projects);
    /// everything re-enters the queue.
    pub fn clear_thumbnails(&mut self) -> Result<()> {
        for (pid, key) in self.index.thumb_keys()? {
            if let Ok(Some(p)) = self.index.project(&pid) {
                if let Ok(dir) = self.project_dir(&p) {
                    let cache = thumbs::project_cache_dir(&dir);
                    let _ = std::fs::remove_file(cache.join(&key));
                    let _ = std::fs::remove_dir(&cache); // only when empty
                    let _ = std::fs::remove_dir(dir.join(".cache"));
                }
            }
        }
        self.index.clear_thumbs()?;
        let dir = thumbs::cache_dir(&self.data_dir);
        if dir.is_dir() {
            std::fs::remove_dir_all(&dir).map_err(crate::error::io_err(&dir))?;
        }
        Ok(())
    }

    // ---- writing ----------------------------------------------------------------------

    /// Applies a metadata change: writes (or lazily creates) project.yaml atomically, then
    /// re-reads the project directory and refreshes the index row. Optimistic UI lives in
    /// the frontend; this is the authoritative step that can fail with `SidecarConflict`.
    pub fn update_metadata(&mut self, project_id: &str, upd: UpdateMetadata) -> Result<Project> {
        let current = self.online_project(project_id)?;
        let dir = self.project_dir(&current)?;
        let (mut sc, on_disk) = match sidecar::read(&dir) {
            Ok(Some((sc, stamp))) => (sc, Some(stamp)),
            Ok(None) => (Sidecar::default(), None),
            Err(EngineError::SidecarInvalid(msg)) => {
                if !upd.force {
                    return Err(EngineError::SidecarInvalid(msg));
                }
                (
                    Sidecar::default(),
                    std::fs::metadata(sidecar::sidecar_path(&dir)).ok().map(|m| stamp_of(&m)),
                )
            }
            Err(e) => return Err(e),
        };
        if !upd.force && on_disk != upd.expected_stamp {
            return Err(EngineError::SidecarConflict);
        }
        let md = &mut sc.metadata;
        if let Some(v) = upd.title {
            md.title = non_empty(v);
        }
        if let Some(v) = upd.creator {
            md.creator = non_empty(v);
        }
        if let Some(v) = upd.license {
            md.license = non_empty(v);
        }
        if let Some(v) = upd.source_url {
            md.source_url = non_empty(v);
        }
        if let Some(v) = upd.description {
            md.description = non_empty(v);
        }
        if let Some(tags) = upd.tags {
            let rules = self.tag_rules_for(&current.root_id).unwrap_or_default();
            let mut clean: Vec<String> = tags
                .into_iter()
                .map(|t| conventions::normalize_tag(&t.trim().to_lowercase(), &rules))
                .filter(|t| !t.is_empty())
                .collect();
            clean.sort();
            clean.dedup();
            md.tags = clean;
        }
        if md.created.is_none() {
            md.created = Some(OffsetDateTime::now_utc().date().to_string());
        }
        if let Some(v) = upd.recommended_material {
            sc.printing.recommended_material = non_empty(v);
        }
        if let Some(v) = upd.supports_required {
            sc.printing.supports_required = Some(v);
        }
        if let Some(v) = upd.notes {
            sc.printing.notes = non_empty(v);
        }
        sidecar::write(&dir, &sc, if upd.force { current_stamp(&dir) } else { on_disk })?;
        self.reindex_dir(&current.root_id, &dir)
    }

    /// Applies one change to many projects (META-6). Each project is written on its own with
    /// the stamp currently on disk, so one unreadable sidecar does not stop the rest; the
    /// report says which ones failed and why.
    pub fn batch_update_metadata(&mut self, project_ids: &[String], upd: &BatchUpdate) -> Result<BatchReport> {
        let add: Vec<String> = upd
            .add_tags
            .iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let remove: Vec<String> = upd
            .remove_tags
            .iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let mut report = BatchReport::default();
        for id in project_ids {
            let result = (|| -> Result<()> {
                let current = self.online_project(id)?;
                let dir = self.project_dir(&current)?;
                let (mut sc, on_disk) = match sidecar::read(&dir)? {
                    Some((sc, stamp)) => (sc, Some(stamp)),
                    None => (Sidecar::default(), None),
                };
                let md = &mut sc.metadata;
                if let Some(v) = &upd.creator {
                    md.creator = non_empty(v.clone());
                }
                if let Some(v) = &upd.license {
                    md.license = non_empty(v.clone());
                }
                let rules = self.tag_rules_for(&current.root_id).unwrap_or_default();
                let mut tags: Vec<String> = md.tags.iter().map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty()).collect();
                tags.extend(add.iter().cloned());
                tags.retain(|t| !remove.contains(t));
                let mut tags: Vec<String> = tags
                    .iter()
                    .map(|t| conventions::normalize_tag(t, &rules))
                    .filter(|t| !t.is_empty())
                    .collect();
                tags.sort();
                tags.dedup();
                md.tags = tags;
                if md.created.is_none() {
                    md.created = Some(OffsetDateTime::now_utc().date().to_string());
                }
                sidecar::write(&dir, &sc, on_disk)?;
                self.reindex_dir(&current.root_id, &dir)?;
                Ok(())
            })();
            match result {
                Ok(()) => report.updated += 1,
                Err(e) => report.failed.push(BatchFailure {
                    project_id: id.clone(),
                    message: e.to_string(),
                }),
            }
        }
        Ok(report)
    }

    /// Whether `dir` is a project after files left it or arrived in it. Where the boundary
    /// rule cannot tell (the folder or a `files/` in it could not be listed), what the index
    /// holds there stays: "could not be read" is not "gone" (rule 3), and taking it for that
    /// here would drop the project together with its favorite and collection entries.
    fn stays_project(&self, root_path: &Path, dir: &Path, indexed: bool) -> Result<bool> {
        let ignore = IgnoreMatcher::new(&self.scan_opts.ignore)?;
        Ok(match scan::project_boundary(dir, &ignore, root_path, &self.scan_opts) {
            Ok(scan::Boundary::Project) => true,
            Ok(scan::Boundary::NotProject) => false,
            Ok(scan::Boundary::Undecided) | Err(_) => indexed,
        })
    }

    /// Re-reads one project directory and refreshes its index row.
    fn reindex_dir(&mut self, root_id: &str, dir: &Path) -> Result<Project> {
        self.reindex_dir_after(root_id, dir, &[])
    }

    /// `reindex_dir` after the app took the files `gone` (relative to the project) out of the
    /// folder: if the folder cannot be read just then, they are not listed "as seen last".
    fn reindex_dir_after(&mut self, root_id: &str, dir: &Path, gone: &[String]) -> Result<Project> {
        let root = self.root(root_id)?;
        let ignore = IgnoreMatcher::new(&self.scan_opts.ignore)?;
        let mut out = scan::ScanOutcome::default();
        let mut fresh = scan::read_project(&root.id, &root.path, dir, &ignore, &mut out)?;
        fresh.favorite = self.collections.is_favorite(&fresh.id);
        self.carry_over_unread(&mut fresh, &out, gone)?;
        self.expand_packed(&mut fresh, dir);
        self.index.upsert_project(&fresh)?;
        fresh.sidecar_stamp = sidecar::read(dir).ok().flatten().map(|(_, s)| s);
        // the cached thumbnail (if still valid for this file state) is known only to the index
        fresh.thumb = self.index.project(&fresh.id)?.and_then(|p| p.thumb);
        Ok(fresh)
    }

    /// Renames the project directory (META-5). Collisions are detected before anything is
    /// touched; favorites and the cached thumbnail follow the project to its new id.
    pub fn rename_project(&mut self, project_id: &str, new_name: &str) -> Result<Project> {
        let new_name = validate_dir_name(new_name)?;
        let current = self.online_project(project_id)?;
        if current.rel_path.is_empty() {
            return Err(EngineError::NotAllowed("the library root itself cannot be renamed".into()));
        }
        let old_dir = self.project_dir(&current)?;
        let parent = old_dir
            .parent()
            .ok_or_else(|| EngineError::NotAllowed("project has no parent directory".into()))?
            .to_path_buf();
        let new_dir = parent.join(&new_name);
        let old_name = old_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if old_name == new_name {
            return self.get_project(project_id);
        }
        let new_rel = match current.rel_path.rsplit_once('/') {
            Some((parent_rel, _)) => format!("{parent_rel}/{new_name}"),
            None => new_name.clone(),
        };
        // `_Originals` or the import's staging folder directly below the root: the scanner
        // skips them, so the project would disappear at the next scan (#121)
        if reserved_rel(&new_rel) {
            return Err(EngineError::NotAllowed(format!("{new_name} is reserved")));
        }
        let case_only = old_name.eq_ignore_ascii_case(&new_name);
        if new_dir.exists() && !case_only {
            return Err(EngineError::AlreadyExists(new_name));
        }
        std::fs::rename(&old_dir, &new_dir).map_err(crate::error::io_err(&old_dir))?;

        let new_id = Project::make_id(&current.root_id, &new_rel);
        self.collections.rename(project_id, &new_id)?;
        self.index.rename_thumb(project_id, &new_id)?;
        self.index.rename_file_thumbs(project_id, &new_id)?;
        self.index.rename_file_hashes(project_id, &new_id)?;
        self.index.remove_project(project_id)?;
        self.reindex_dir(&current.root_id, &new_dir)
    }

    // ---- metadata hints (META-7, stage 1) ------------------------------------------------

    fn known_creators(&self) -> Result<Vec<String>> {
        Ok(self.index.facets(None)?.creators.into_iter().map(|c| c.value).collect())
    }

    /// Creator, license and source-link hints for one project, best first. Read-only.
    pub fn project_hints(&self, project_id: &str) -> Result<hints::Hints> {
        let p = self.online_project(project_id)?;
        let dir = self.project_dir(&p)?;
        let mut h = detect_hints(&p, &dir, &self.known_creators()?);
        self.page_hints(&p, &mut h);
        if let Some(d) = self.settings.get().dismissed_hints.get(project_id) {
            h.creator.retain(|c| !d.iter().any(|x| hints::fold(x) == hints::fold(&c.value)));
        }
        Ok(h)
    }

    /// Every online project without a creator, grouped by the creator the hints propose.
    /// Per-project hints are combined with a library-wide pass over file-name prefixes, so a
    /// single "Cinderwing3D Baby Rose.stl" still finds its siblings.
    pub fn creator_suggestions(&self) -> Result<CreatorSuggestions> {
        let known = self.known_creators()?;
        let dismissed = &self.settings.get().dismissed_hints;
        let mut candidates: Vec<(ProjectSummary, Project)> = Vec::new();
        for s in self.index.list(&ListQuery::default(), None)? {
            if s.creator.is_some() || s.offline {
                continue;
            }
            if let Some(p) = self.index.project(&s.id)? {
                candidates.push((s, p));
            }
        }
        let stems: Vec<(String, Vec<String>)> = candidates
            .iter()
            .map(|(s, p)| {
                (
                    s.id.clone(),
                    p.files
                        .iter()
                        .filter(|f| f.kind == FileKind::Model)
                        .map(|f| {
                            let base = f.name.rsplit_once('.').map(|(b, _)| b).unwrap_or(&f.name);
                            base.replace(['_', '-', '.'], " ").split_whitespace().collect::<Vec<_>>().join(" ")
                        })
                        .collect(),
                )
            })
            .collect();
        let library = hints::library_prefixes(&stems, 3);
        let mut groups: BTreeMap<String, CreatorSuggestion> = BTreeMap::new();
        let mut out = CreatorSuggestions::default();
        for (summary, project) in candidates {
            let dir = match self.project_dir(&project) {
                Ok(d) => d,
                Err(_) => continue,
            };
            let mut h = detect_hints(&project, &dir, &known);
            self.page_hints(&project, &mut h);
            if let Some((prefix, support)) = library.get(&summary.id) {
                let conf = if *support >= 5 { 65 } else { 58 };
                let value = known
                    .iter()
                    .find(|k| hints::fold(k) == hints::fold(prefix))
                    .cloned()
                    .unwrap_or_else(|| prefix.clone());
                h.creator.push(hints::Hint {
                    value,
                    source: hints::HintSource::Library,
                    confidence: conf,
                });
                h.creator.sort_by_key(|x| std::cmp::Reverse(x.confidence));
            }
            let dismissed_here = dismissed.get(&summary.id);
            let had_any = !h.creator.is_empty();
            if let Some(d) = dismissed_here {
                h.creator.retain(|c| !d.iter().any(|x| hints::fold(x) == hints::fold(&c.value)));
            }
            let Some(best) = h.creator.first() else {
                if had_any {
                    out.dismissed += 1;
                } else {
                    out.without_hint += 1;
                }
                continue;
            };
            let key = hints::fold(&best.value);
            let g = groups.entry(key).or_insert_with(|| CreatorSuggestion {
                creator: best.value.clone(),
                confidence: 0,
                projects: Vec::new(),
            });
            g.confidence = g.confidence.max(best.confidence);
            g.projects.push(SuggestedProject {
                project: summary,
                source: best.source,
                confidence: best.confidence,
            });
        }
        let mut list: Vec<CreatorSuggestion> = groups.into_values().collect();
        for g in &mut list {
            g.projects
                .sort_by(|a, b| b.confidence.cmp(&a.confidence).then(a.project.rel_path.cmp(&b.project.rel_path)));
        }
        list.sort_by(|a, b| {
            b.projects
                .len()
                .cmp(&a.projects.len())
                .then(b.confidence.cmp(&a.confidence))
                .then(a.creator.cmp(&b.creator))
        });
        out.groups = list;
        Ok(out)
    }

    /// Remembers that a creator hint is wrong for this project; it is not offered again.
    pub fn dismiss_creator_hint(&mut self, project_id: &str, value: &str) -> Result<()> {
        let pid = project_id.to_string();
        let v = value.trim().to_string();
        self.settings.update(|s| {
            let list = s.dismissed_hints.entry(pid).or_default();
            if !list.iter().any(|x| x == &v) {
                list.push(v);
            }
        })?;
        Ok(())
    }

    /// Finds projects that share model files by content (LIB-8). Only files whose size
    /// matches a file in another project are hashed (SHA-256, all cores); hashes are cached
    /// per file size and mtime, so a second run touches only changed files.
    pub fn find_duplicates(&mut self, mut progress: impl FnMut(HashProgress)) -> Result<DuplicateReport> {
        use std::collections::{BTreeMap, BTreeSet, HashMap};
        self.index.prune_file_hashes()?;
        let files = self.index.model_files()?;
        let mut models_per_project: HashMap<String, u32> = HashMap::new();
        let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
        for (i, (pid, _, size, _)) in files.iter().enumerate() {
            *models_per_project.entry(pid.clone()).or_default() += 1;
            by_size.entry(*size).or_default().push(i);
        }
        let candidates: Vec<usize> = by_size
            .values()
            .filter(|idx| idx.iter().map(|&i| &files[i].0).collect::<BTreeSet<_>>().len() >= 2)
            .flatten()
            .copied()
            .collect();
        let cached = self.index.file_hashes()?;
        let mut hashes: HashMap<usize, String> = HashMap::new();
        let mut todo: Vec<usize> = Vec::new();
        for &i in &candidates {
            let (pid, rel, size, modified) = &files[i];
            match cached.get(&(pid.clone(), rel.clone())) {
                Some((s, m, sha)) if s == size && m == modified => {
                    hashes.insert(i, sha.clone());
                }
                _ => todo.push(i),
            }
        }
        let total = todo.len() as u32;
        progress(HashProgress { done: 0, total });
        let mut done = 0u32;
        let roots: HashMap<String, PathBuf> = self.roots()?.into_iter().map(|r| (r.id, r.path)).collect();
        // packed projects: their models are hashed straight from the archive (LIB-9)
        let packed_of: HashMap<String, String> = self
            .index
            .list(&ListQuery::default(), None)?
            .into_iter()
            .filter_map(|p| p.packed.map(|a| (p.id, a)))
            .collect();
        for chunk in todo.chunks(32) {
            let sources: Vec<Option<Located>> = chunk
                .iter()
                .map(|&i| {
                    let (pid, rel, _, _) = &files[i];
                    let (root_id, proj_rel) = Project::split_id(pid)?;
                    let root = roots.get(root_id)?;
                    let dir = if proj_rel.is_empty() { root.clone() } else { root.join(proj_rel) };
                    Some(located_at(packed_of.get(pid).map(|s| s.as_str()), &dir, rel))
                })
                .collect();
            let present: Vec<Located> = sources.iter().flatten().cloned().collect();
            let mut results = hash::sha256_located(&present).into_iter();
            let mut rows = Vec::new();
            for (&i, source) in chunk.iter().zip(sources.iter()) {
                if source.is_none() {
                    continue;
                }
                if let Some(Ok(sha)) = results.next() {
                    let (pid, rel, size, modified) = &files[i];
                    hashes.insert(i, sha.clone());
                    rows.push((pid.clone(), rel.clone(), *size, modified.clone(), sha.clone()));
                }
            }
            self.index.set_file_hashes(&rows)?;
            done += chunk.len() as u32;
            progress(HashProgress { done, total });
        }

        // project -> its hashed files; hash -> projects holding it
        let mut per_project: HashMap<&str, BTreeMap<&str, u64>> = HashMap::new();
        let mut holders: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        for (&i, sha) in &hashes {
            let (pid, _, size, _) = &files[i];
            per_project.entry(pid.as_str()).or_default().insert(sha.as_str(), *size);
            holders.entry(sha.as_str()).or_default().insert(pid.as_str());
        }
        // union-find over projects that share at least one file
        let ids: Vec<&str> = per_project.keys().copied().collect();
        let pos: HashMap<&str, usize> = ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        let mut parent: Vec<usize> = (0..ids.len()).collect();
        fn find(parent: &mut [usize], i: usize) -> usize {
            let mut r = i;
            while parent[r] != r {
                r = parent[r];
            }
            let mut c = i;
            while parent[c] != r {
                let next = parent[c];
                parent[c] = r;
                c = next;
            }
            r
        }
        for members in holders.values().filter(|m| m.len() >= 2) {
            let mut it = members.iter();
            let first = find(&mut parent, pos[it.next().unwrap()]);
            for m in it {
                let r = find(&mut parent, pos[m]);
                parent[r] = first;
            }
        }
        let mut components: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
        for (i, id) in ids.iter().enumerate() {
            let r = find(&mut parent, i);
            components.entry(r).or_default().push(id);
        }
        let summaries: HashMap<String, ProjectSummary> = self
            .index
            .list(&ListQuery::default(), None)?
            .into_iter()
            .map(|p| (p.id.clone(), p))
            .collect();
        let mut groups = Vec::new();
        for members in components.values().filter(|m| m.len() >= 2) {
            let shared: BTreeMap<&str, u64> = members
                .iter()
                .flat_map(|m| per_project[m].iter())
                .filter(|(sha, _)| holders[**sha].len() >= 2)
                .map(|(sha, size)| (*sha, *size))
                .collect();
            let first = &per_project[members[0]];
            let identical = members.iter().all(|m| {
                let mine = &per_project[m];
                mine.len() == first.len()
                    && mine.keys().eq(first.keys())
                    && models_per_project.get(*m).copied().unwrap_or(0) as usize == mine.len()
            });
            let fully_hashed = |m: &str| models_per_project.get(m).copied().unwrap_or(0) as usize == per_project[m].len();
            let mut rows: Vec<DuplicateMember> = members
                .iter()
                .filter_map(|m| {
                    let project = summaries.get(*m)?.clone();
                    let mine = &per_project[m];
                    let covers = members
                        .iter()
                        .filter(|o| *o != m && fully_hashed(o) && per_project[*o].keys().all(|k| mine.contains_key(k)))
                        .map(|o| (*o).to_string())
                        .collect();
                    let mut shared_rows: Vec<SharedFile> = hashes
                        .iter()
                        .filter(|(i, sha)| files[**i].0 == *m && shared.contains_key(sha.as_str()))
                        .map(|(i, sha)| SharedFile {
                            rel_path: files[*i].1.clone(),
                            also_in: holders[sha.as_str()].iter().filter(|o| **o != *m).map(|o| o.to_string()).collect(),
                        })
                        .collect();
                    shared_rows.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
                    Some(DuplicateMember {
                        shared_files: mine.keys().filter(|k| shared.contains_key(*k)).count() as u32,
                        model_files: models_per_project.get(*m).copied().unwrap_or(0),
                        covers,
                        shared: shared_rows,
                        project,
                    })
                })
                .collect();
            if rows.len() < 2 {
                continue;
            }
            rows.sort_by(|a, b| a.project.rel_path.cmp(&b.project.rel_path));
            groups.push(DuplicateGroup {
                kind: if identical {
                    DuplicateKind::Identical
                } else {
                    DuplicateKind::Overlap
                },
                files: shared.len() as u32,
                bytes: shared.values().sum(),
                members: rows,
            });
        }
        groups.sort_by(|a, b| {
            (b.kind == DuplicateKind::Identical)
                .cmp(&(a.kind == DuplicateKind::Identical))
                .then(b.bytes.cmp(&a.bytes))
        });
        Ok(DuplicateReport {
            groups,
            candidates: candidates.len() as u32,
            hashed: total,
        })
    }

    /// Moves project folders into another folder of any root (IMP-7). The destination is
    /// created when missing and must not lie inside a project (nested projects are ignored
    /// by the scanner). Collections, favorites and cached thumbnails follow each project,
    /// nested projects inside a moved folder included; a different volume is handled by
    /// copying and removing.
    pub fn move_projects(&mut self, project_ids: &[String], dest_root: &str, dest_rel: &str) -> Result<MoveReport> {
        let root = self.root(dest_root)?;
        let dest_rel = dest_rel.trim_matches('/').to_string();
        if Path::new(&dest_rel).components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(EngineError::NotAllowed(format!("path escapes the root: {dest_rel}")));
        }
        for seg in dest_rel.split('/').filter(|s| !s.is_empty()) {
            validate_dir_name(seg)?;
        }
        // As in `move_files`: the checks below compare with the index, which spells paths as
        // the disk does. `gridfinity/bins` is the project `Gridfinity/Bins` where case does
        // not tell names apart, and a project moved "next to it" would land inside it.
        let dest_rel = on_disk_rel(&root.path, &dest_rel);
        if reserved_rel(&dest_rel) {
            return Err(EngineError::NotAllowed(format!("{dest_rel} is reserved")));
        }
        if root.status == RootStatus::Offline {
            return Err(EngineError::RootOffline(root.path));
        }
        // the destination must not be a project or sit inside one
        let in_dest_root = self.index.list(
            &ListQuery {
                root_id: Some(dest_root.to_string()),
                ..Default::default()
            },
            None,
        )?;
        if in_dest_root.iter().any(|p| {
            p.rel_path == dest_rel || (p.rel_path.is_empty() && !dest_rel.is_empty()) || dest_rel.starts_with(&format!("{}/", p.rel_path))
        }) {
            return Err(EngineError::NotAllowed(format!(
                "{dest_rel}: a project folder cannot contain other projects"
            )));
        }
        let dest_dir = if dest_rel.is_empty() {
            root.path.clone()
        } else {
            root.path.join(&dest_rel)
        };
        std::fs::create_dir_all(&dest_dir).map_err(crate::error::io_err(&dest_dir))?;

        let mut report = MoveReport::default();
        for id in project_ids {
            match self.move_one(id, dest_root, &dest_rel, &dest_dir) {
                Ok(p) => report.moved.push(p),
                Err(e) => report.failed.push(BatchFailure {
                    project_id: id.clone(),
                    message: e.to_string(),
                }),
            }
        }
        Ok(report)
    }

    fn move_one(&mut self, project_id: &str, dest_root: &str, dest_rel: &str, dest_dir: &Path) -> Result<Project> {
        let current = self.online_project(project_id)?;
        if current.rel_path.is_empty() {
            return Err(EngineError::NotAllowed("the library root itself cannot be moved".into()));
        }
        let old_dir = self.project_dir(&current)?;
        let name = old_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| EngineError::NotAllowed("project has no folder name".into()))?;
        let parent_rel = current.rel_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        if current.root_id == dest_root {
            if parent_rel == dest_rel {
                return Ok(current); // already there
            }
            if dest_rel == current.rel_path || dest_rel.starts_with(&format!("{}/", current.rel_path)) {
                return Err(EngineError::NotAllowed("a project cannot be moved into itself".into()));
            }
        }
        // a project that is called like one of the app's own folders cannot land where the
        // scanner takes that name for the app's (`Parts/_Originals` moved to the root)
        let new_rel = if dest_rel.is_empty() {
            name.clone()
        } else {
            format!("{dest_rel}/{name}")
        };
        if reserved_rel(&new_rel) {
            return Err(EngineError::NotAllowed(format!("{new_rel} is reserved")));
        }
        let new_dir = dest_dir.join(&name);
        if new_dir.exists() {
            return Err(EngineError::AlreadyExists(name));
        }
        // nested projects travel with the folder: remember them before the ids change
        let nested: Vec<(String, String)> = self
            .index
            .list(
                &ListQuery {
                    root_id: Some(current.root_id.clone()),
                    path_prefix: Some(current.rel_path.clone()),
                    ..Default::default()
                },
                None,
            )?
            .into_iter()
            .filter(|p| p.id != current.id)
            .map(|p| (p.id, p.rel_path))
            .collect();
        move_dir(&old_dir, &new_dir).map_err(|e| EngineError::Io {
            path: old_dir.clone(),
            source: e,
        })?;
        let new_rel = if dest_rel.is_empty() {
            name.clone()
        } else {
            format!("{dest_rel}/{name}")
        };
        let mut nested_dirs = Vec::new();
        let mut all = nested.clone();
        all.push((project_id.to_string(), current.rel_path.clone()));
        for (old_id, old_rel) in &all {
            let suffix = &old_rel[current.rel_path.len()..];
            let rel = format!("{new_rel}{suffix}");
            let new_id = Project::make_id(dest_root, &rel);
            self.collections.rename(old_id, &new_id)?;
            self.index.rename_thumb(old_id, &new_id)?;
            self.index.rename_file_thumbs(old_id, &new_id)?;
            self.index.rename_file_hashes(old_id, &new_id)?;
            self.index.remove_project(old_id)?;
            if old_id != project_id {
                nested_dirs.push(rel);
            }
        }
        let root_path = self.root(dest_root)?.path;
        for rel in nested_dirs {
            let _ = self.reindex_dir(dest_root, &root_path.join(&rel));
        }
        self.reindex_dir(dest_root, &new_dir)
    }

    /// Moves the whole project directory to the trash (IMP-5) and forgets it.
    pub fn delete_project(&mut self, project_id: &str) -> Result<()> {
        let current = self.online_project(project_id)?;
        if current.rel_path.is_empty() {
            return Err(EngineError::NotAllowed(
                "the library root itself cannot be deleted; remove it in settings".into(),
            ));
        }
        let dir = self.project_dir(&current)?;
        (self.deleter)(&dir).map_err(|e| EngineError::Io {
            path: dir.clone(),
            source: e,
        })?;
        let _ = self.remove_thumb_files(&current);
        let keys = self.index.clear_file_thumbs(project_id)?;
        self.remove_cached_pngs(&current, &keys);
        self.collections.forget(project_id)?;
        self.index.remove_project(project_id)?;
        Ok(())
    }

    /// Moves files of one project into a folder of a root (#57): an existing project, or a
    /// new folder that becomes one once a model lands in it. The destination follows the
    /// rules of `move_projects` (valid names, nothing reserved, never inside another
    /// project). Each file fails alone; a source left without models and sidecar is dropped.
    pub fn move_files(&mut self, project_id: &str, rels: &[String], dest: &MoveFilesDest) -> Result<MoveFilesReport> {
        let current = self.online_project(project_id)?;
        let root = self.root(&dest.root_id)?;
        if root.status == RootStatus::Offline {
            return Err(EngineError::RootOffline(root.path));
        }
        let dest_rel = dest.rel.trim_matches('/').to_string();
        if dest_rel.is_empty() {
            return Err(EngineError::NotAllowed("files cannot be moved into the library root itself".into()));
        }
        if Path::new(&dest_rel).components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(EngineError::NotAllowed(format!("path escapes the root: {dest_rel}")));
        }
        for seg in dest_rel.split('/') {
            validate_dir_name(seg)?;
        }
        // The checks below compare with the paths the index holds, which are spelled as the
        // disk spells them. Where upper and lower case are one name to the file system,
        // `gridfinity` is the folder `Gridfinity`, and has to be told so before it passes
        // for a new folder next to the projects in it (#121).
        let dest_rel = on_disk_rel(&root.path, &dest_rel);
        if reserved_rel(&dest_rel)
            || dest_rel
                .split('/')
                .any(|s| import::SPECIAL_DIRS.iter().any(|r| r.eq_ignore_ascii_case(s)))
        {
            return Err(EngineError::NotAllowed(format!("{dest_rel} is reserved")));
        }
        if dest.root_id == current.root_id && dest_rel == current.rel_path {
            return Err(EngineError::NotAllowed("the files are in that project already".into()));
        }
        // the destination may be a project, but never a folder inside one
        let in_dest_root = self.index.list(
            &ListQuery {
                root_id: Some(dest.root_id.clone()),
                ..Default::default()
            },
            None,
        )?;
        if in_dest_root
            .iter()
            .any(|p| (p.rel_path.is_empty() && !dest_rel.is_empty()) || dest_rel.starts_with(&format!("{}/", p.rel_path)))
        {
            return Err(EngineError::NotAllowed(format!("{dest_rel}: lies inside another project")));
        }
        // Nor a folder above projects: a model file directly in it makes that folder a
        // project, and the scanner then takes everything below for its files. The projects
        // there would be gone from the library, their sidecars "nested, ignored" (#121).
        let above = format!("{dest_rel}/");
        if let Some(below) = in_dest_root.iter().find(|p| p.rel_path.starts_with(&above)) {
            return Err(EngineError::NotAllowed(format!(
                "{dest_rel}: holds other projects ({}); files go into a project or a new folder",
                below.rel_path
            )));
        }
        let dest_dir = root.path.join(&dest_rel);
        std::fs::create_dir_all(&dest_dir).map_err(crate::error::io_err(&dest_dir))?;
        let src_dir = self.project_dir(&current)?;
        let mut report = MoveFilesReport::default();
        let mut left: Vec<String> = Vec::new();
        for rel in rels {
            let outcome = (|| -> Result<String> {
                if Path::new(rel)
                    .file_name()
                    .map(|n| n == crate::model::SIDECAR_FILE_NAME)
                    .unwrap_or(false)
                {
                    return Err(EngineError::NotAllowed("project.yaml stays with its project".into()));
                }
                if current.packed.as_deref() == Some(rel.as_str()) {
                    return Err(EngineError::NotAllowed(format!(
                        "{rel} holds this project's models; unpack the project first"
                    )));
                }
                let from = self.resolve_file(project_id, rel)?;
                let name = from
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .ok_or_else(|| EngineError::NotAllowed(format!("{rel}: no file name")))?;
                let to = dest_dir.join(&name);
                if to.exists() {
                    return Err(EngineError::AlreadyExists(name));
                }
                move_file(&from, &to).map_err(|e| EngineError::Io {
                    path: from.clone(),
                    source: e,
                })?;
                Ok(name)
            })();
            match outcome {
                Ok(name) => {
                    report.moved.push(name);
                    left.push(rel.clone());
                }
                Err(e) => report.failed.push(BatchFailure {
                    project_id: rel.clone(),
                    message: e.to_string(),
                }),
            }
        }
        if report.moved.is_empty() {
            let _ = std::fs::remove_dir(&dest_dir); // only when we created it empty
            report.source = Some(current);
            return Ok(report);
        }
        let dest_indexed = self.index.project(&Project::make_id(&dest.root_id, &dest_rel))?.is_some();
        if self.stays_project(&root.path, &dest_dir, dest_indexed)? {
            report.dest = Some(self.reindex_dir(&dest.root_id, &dest_dir)?);
        }
        let src_root = self.root(&current.root_id)?;
        if self.stays_project(&src_root.path, &src_dir, true)? {
            report.source = Some(self.reindex_dir_after(&current.root_id, &src_dir, &left)?);
        } else {
            self.collections.forget(project_id)?;
            self.index.remove_project(project_id)?;
        }
        Ok(report)
    }

    /// Folders under `rel` (or the whole root) that hold nothing at all, deepest first, so a
    /// parent emptied by its children is listed too. The root itself, the app's folders and
    /// the inbox/originals folders are never candidates. With `dry_run` nothing is removed;
    /// removal uses the plain directory removal, there is nothing to send to the trash.
    pub fn prune_empty_dirs(&mut self, root_id: &str, rel: Option<&str>, dry_run: bool) -> Result<Vec<String>> {
        let root = self.root(root_id)?;
        if root.status == RootStatus::Offline {
            return Err(EngineError::RootOffline(root.path));
        }
        let rel = rel.unwrap_or("").trim_matches('/').to_string();
        if Path::new(&rel).components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(EngineError::NotAllowed(format!("path escapes the root: {rel}")));
        }
        let start = if rel.is_empty() { root.path.clone() } else { root.path.join(&rel) };
        if !start.is_dir() {
            return Err(EngineError::NotAllowed(format!("{rel}: not a folder of this root")));
        }
        fn visit(dir: &Path, root: &Path, out: &mut Vec<String>) -> bool {
            let Ok(rd) = std::fs::read_dir(dir) else { return false };
            let mut empty = true;
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if is_dir {
                    let protected = dir == root
                        && (scan::APP_DIRS.contains(&name.as_str()) || import::SPECIAL_DIRS.iter().any(|s| s.eq_ignore_ascii_case(&name)));
                    if protected || !visit(&entry.path(), root, out) {
                        empty = false;
                    }
                } else {
                    empty = false;
                }
            }
            if empty && dir != root {
                out.push(scan::to_rel_string(dir.strip_prefix(root).unwrap_or(dir)));
            }
            empty
        }
        let mut found = Vec::new();
        visit(&start, &root.path, &mut found);
        // deepest first so a parent goes after its children, then by name
        found.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()).then_with(|| a.cmp(b)));
        if !dry_run {
            for r in &found {
                let dir = root.path.join(r);
                std::fs::remove_dir(&dir).map_err(crate::error::io_err(&dir))?;
            }
        }
        Ok(found)
    }

    /// Moves one file of a project to the trash. Returns the refreshed project, or `None`
    /// when the directory no longer qualifies as a project (no model, no sidecar) and was
    /// dropped from the index.
    pub fn delete_file(&mut self, project_id: &str, rel: &str) -> Result<Option<Project>> {
        let current = self.online_project(project_id)?;
        if Path::new(rel)
            .file_name()
            .map(|n| n == crate::model::SIDECAR_FILE_NAME)
            .unwrap_or(false)
        {
            return Err(EngineError::NotAllowed("project.yaml is managed by the app".into()));
        }
        if current.packed.as_deref() == Some(rel) {
            return Err(EngineError::NotAllowed(format!(
                "{rel} holds this project's models; unpack the project or delete the whole project"
            )));
        }
        let path = self.resolve_file(project_id, rel)?;
        (self.deleter)(&path).map_err(|e| EngineError::Io {
            path: path.clone(),
            source: e,
        })?;
        let dir = self.project_dir(&current)?;
        let root_path = self.root(&current.root_id)?.path;
        if self.stays_project(&root_path, &dir, true)? {
            Ok(Some(self.reindex_dir_after(&current.root_id, &dir, &[rel.to_string()])?))
        } else {
            self.collections.forget(project_id)?;
            self.index.remove_project(project_id)?;
            Ok(None)
        }
    }

    // ---- packed projects (LIB-9) ---------------------------------------------------------

    /// Packs a project's loose model files into `<folder>.zip` inside the project folder and
    /// names it in project.yaml. The archive is written next to its final name, renamed,
    /// read back and compared with the files on disk; only then do the loose files go to
    /// the trash. Other files (images, readmes) stay as they are. Returns the project and
    /// notes about loose files that could not be removed.
    pub fn pack_project(&mut self, project_id: &str, progress: &mut dyn FnMut(PackProgress)) -> Result<(Project, Vec<String>)> {
        let current = self.online_project(project_id)?;
        if current.rel_path.is_empty() {
            return Err(EngineError::NotAllowed("the library root itself cannot be packed".into()));
        }
        if current.packed.is_some() {
            return Err(EngineError::NotAllowed("the project is packed already".into()));
        }
        let dir = self.project_dir(&current)?;
        let root_path = self.root(&current.root_id)?.path;
        let ignore = IgnoreMatcher::new(&self.scan_opts.ignore)?;
        let rels: Vec<String> = current
            .files
            .iter()
            .filter(|f| f.kind == FileKind::Model)
            .map(|f| f.rel_path.clone())
            .collect();
        if rels.is_empty() {
            return Err(EngineError::NotAllowed("the project has no model files to pack".into()));
        }
        // a sidecar that does not parse stops this before anything is written
        let (mut sc, stamp) = match sidecar::read(&dir)? {
            Some((sc, stamp)) => (sc, Some(stamp)),
            None => (Sidecar::default(), None),
        };
        let folder = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "models".to_string());
        let archive = import::unique_file_name(&dir, &format!("{folder}.zip"));
        let archive_rel = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let total = rels.len() as u32;
        let mut step = |phase: &str, index: usize, name: &str| {
            progress(PackProgress {
                project_id: project_id.to_string(),
                phase: phase.to_string(),
                index: index as u32,
                total,
                name: name.to_string(),
            })
        };
        packed::write_archive(&archive, &dir, &rels, |i, name| step("pack", i, name))?;
        step("verify", rels.len(), &archive_rel);
        let checked = packed::verify_archive(&archive, &dir, &rels).and_then(|_| {
            sc.packed = Some(archive_rel.clone());
            sidecar::write(&dir, &sc, stamp).map(|_| ())
        });
        if let Err(e) = checked {
            let _ = std::fs::remove_file(&archive);
            return Err(e);
        }
        // from here on the archive is the project's content; a loose file that cannot be
        // removed is listed next to its packed copy until someone removes it
        let mut notes = Vec::new();
        for rel in &rels {
            let path = dir.join(rel);
            if let Err(e) = (self.deleter)(&path) {
                notes.push(format!("{rel}: packed, but the loose file could not be removed: {e}"));
            }
        }
        // no empty folders stay behind (#71): the ones the models left, and ones that were
        // empty before, since unpacking only brings back folders that hold a file
        remove_empty_subdirs(&dir, &root_path, &ignore);
        self.remove_thumb_files(&current)?;
        self.index.clear_thumb(&current.id)?;
        Ok((self.reindex_dir(&current.root_id, &dir)?, notes))
    }

    /// Extracts a packed project's archive back into its folder and drops the `packed:` key.
    /// Nothing is overwritten: an entry whose target exists stops the whole thing before a
    /// file is written. A download bundle's single wrapper folder is stripped as an import
    /// would; an archive this app packed keeps its layout. The archive stays as an
    /// attachment with `keep_archive`, otherwise it goes to the trash.
    pub fn unpack_project(
        &mut self,
        project_id: &str,
        keep_archive: bool,
        progress: &mut dyn FnMut(PackProgress),
    ) -> Result<(Project, Vec<String>)> {
        let current = self.online_project(project_id)?;
        let Some(archive_rel) = current.packed.clone() else {
            return Err(EngineError::NotAllowed("the project is not packed".into()));
        };
        let dir = self.project_dir(&current)?;
        let root_path = self.root(&current.root_id)?.path;
        let ignore = IgnoreMatcher::new(&self.scan_opts.ignore)?;
        let archive = dir.join(&archive_rel);
        let (mut sc, stamp) = match sidecar::read(&dir)? {
            Some((sc, stamp)) => (sc, Some(stamp)),
            None => (Sidecar::default(), None),
        };
        let strip = {
            let all = packed::list_entries(&archive)?;
            packed::strip_prefix(&archive, &all)
        };
        // the project's own project.yaml wins over one inside the archive
        let (entries, unreadable): (Vec<packed::PackedEntry>, Vec<packed::PackedEntry>) = packed::list_entries(&archive)?
            .into_iter()
            .filter(|e| packed::unpacked_rel(&e.name, strip.as_deref()) != crate::model::SIDECAR_FILE_NAME)
            .partition(|e| e.unreadable.is_none());
        // What this build cannot decode stays in the archive, and so the archive stays in the
        // project whatever was asked: it is the only copy of those files (#118).
        let keep_archive = keep_archive || !unreadable.is_empty();
        // Nothing that can be unpacked: dropping `packed:` would leave a project without its
        // files in the listing and with no way to try again. It stays packed as it is.
        if entries.is_empty() && !unreadable.is_empty() {
            return Err(EngineError::NotAllowed(format!(
                "{archive_rel}: none of its {} file(s) can be unpacked here ({}); open the archive with another program",
                unreadable.len(),
                unreadable[0].unreadable.as_deref().unwrap_or("unreadable"),
            )));
        }
        for e in &entries {
            let rel = packed::unpacked_rel(&e.name, strip.as_deref());
            if dir.join(&rel).exists() {
                return Err(EngineError::AlreadyExists(rel));
            }
        }
        let total = entries.len() as u32;
        // extract next to the project's files first, so a failure half way leaves nothing behind
        let staging = dir.join(".meshkeep").join("unpack");
        if staging.exists() {
            std::fs::remove_dir_all(&staging).map_err(crate::error::io_err(&staging))?;
        }
        let cleanup = |staging: &Path| {
            let _ = std::fs::remove_dir_all(staging);
            let _ = std::fs::remove_dir(staging.parent().unwrap_or(staging)); // `.meshkeep`, when empty
        };
        let written = match packed::extract_all(&archive, &entries, strip.as_deref(), &staging, |i, name| {
            progress(PackProgress {
                project_id: project_id.to_string(),
                phase: "unpack".to_string(),
                index: i as u32,
                total,
                name: name.to_string(),
            })
        }) {
            Ok(w) => w,
            Err(e) => {
                cleanup(&staging);
                return Err(e);
            }
        };
        let mut placed: Vec<PathBuf> = Vec::new();
        let moved = (|| -> Result<()> {
            for rel in &written {
                let to = dir.join(rel);
                if let Some(parent) = to.parent() {
                    std::fs::create_dir_all(parent).map_err(crate::error::io_err(parent))?;
                }
                move_file(&staging.join(rel), &to).map_err(crate::error::io_err(&to))?;
                placed.push(to);
            }
            sc.packed = None;
            // a preview that pointed into the archive follows the file to its new place
            if let Some(inner) = sc.thumbnail.as_deref().and_then(|t| t.strip_prefix(&format!("{archive_rel}/"))) {
                sc.thumbnail = Some(packed::unpacked_rel(inner, strip.as_deref()));
            }
            sidecar::write(&dir, &sc, stamp).map(|_| ())
        })();
        cleanup(&staging);
        if let Err(e) = moved {
            for p in &placed {
                let _ = std::fs::remove_file(p);
            }
            remove_empty_subdirs(&dir, &root_path, &ignore);
            return Err(e);
        }
        let mut notes = Vec::new();
        if !unreadable.is_empty() {
            let names: Vec<&str> = unreadable.iter().take(5).map(|e| e.name.as_str()).collect();
            let more = if unreadable.len() > names.len() { ", ..." } else { "" };
            notes.push(format!(
                "{archive_rel}: {} file(s) could not be unpacked ({}{more}); the archive was kept, open it with another program for those",
                unreadable.len(),
                names.join(", "),
            ));
        }
        if !keep_archive {
            if let Err(e) = (self.deleter)(&archive) {
                notes.push(format!("{archive_rel}: unpacked, but the archive could not be removed: {e}"));
            }
        }
        self.remove_thumb_files(&current)?;
        self.index.clear_thumb(&current.id)?;
        Ok((self.reindex_dir(&current.root_id, &dir)?, notes))
    }

    /// `pack_project` for many; one project that fails does not stop the others.
    pub fn pack_projects(&mut self, project_ids: &[String], mut progress: impl FnMut(PackProgress)) -> PackReport {
        let mut report = PackReport::default();
        for id in project_ids {
            let before = self.index.project(id).ok().flatten().map(|p| p.total_bytes).unwrap_or(0);
            match self.pack_project(id, &mut progress) {
                Ok((p, notes)) => {
                    report.bytes_before += before;
                    report.bytes_after += p.total_bytes;
                    report.warnings.extend(notes.into_iter().map(|n| format!("{}: {n}", p.rel_path)));
                    report.projects.push(p);
                }
                Err(e) => report.failed.push(BatchFailure {
                    project_id: id.clone(),
                    message: e.to_string(),
                }),
            }
        }
        report
    }

    /// `unpack_project` for many; one project that fails does not stop the others.
    pub fn unpack_projects(&mut self, project_ids: &[String], keep_archive: bool, mut progress: impl FnMut(PackProgress)) -> PackReport {
        let mut report = PackReport::default();
        for id in project_ids {
            let before = self.index.project(id).ok().flatten().map(|p| p.total_bytes).unwrap_or(0);
            match self.unpack_project(id, keep_archive, &mut progress) {
                Ok((p, notes)) => {
                    report.bytes_before += before;
                    report.bytes_after += p.total_bytes;
                    report.warnings.extend(notes.into_iter().map(|n| format!("{}: {n}", p.rel_path)));
                    report.projects.push(p);
                }
                Err(e) => report.failed.push(BatchFailure {
                    project_id: id.clone(),
                    message: e.to_string(),
                }),
            }
        }
        report
    }
}

/// Removes directories below `dir` that hold nothing at all (after packing or a rolled back
/// unpack), deepest first, so a parent emptied by its children goes too. `dir` itself stays,
/// links are not followed, and the app's folders and ignored ones (`.git`, `.meshkeep`, ...)
/// are not entered: what the scanner leaves alone, this leaves alone. Best effort: a folder
/// that cannot be removed simply stays.
fn remove_empty_subdirs(dir: &Path, root: &Path, ignore: &IgnoreMatcher) {
    let mut dirs: Vec<PathBuf> = walkdir::WalkDir::new(dir)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let app_owned = e.depth() == 1 && scan::APP_DIRS.iter().any(|d| e.file_name() == *d);
            !app_owned && !ignore.is_ignored(e.path().strip_prefix(root).unwrap_or(e.path()))
        })
        .flatten()
        .filter(|e| e.file_type().is_dir())
        .map(|e| e.into_path())
        .collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for d in dirs {
        let _ = std::fs::remove_dir(&d); // fails while anything is left inside, which is the point
    }
}

/// One file: `rename`, or copy + remove across volumes.
fn move_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    std::fs::copy(src, dst)?;
    std::fs::remove_file(src)
}

/// Windows-safe directory names (the stricter platform wins so libraries stay portable).
/// `rename` when source and destination share a volume, copy + remove otherwise.
fn move_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    fn copy_all(src: &Path, dst: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let target = dst.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_all(&entry.path(), &target)?;
            } else {
                std::fs::copy(entry.path(), &target)?;
            }
        }
        Ok(())
    }
    if let Err(e) = copy_all(src, dst) {
        let _ = std::fs::remove_dir_all(dst);
        return Err(e);
    }
    std::fs::remove_dir_all(src)
}

/// `rel` lies below the folder `dir` (both relative to a root); an empty `dir` is the root.
fn lies_below(rel: &str, dir: &str) -> bool {
    if dir.is_empty() {
        return !rel.is_empty();
    }
    rel.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

/// `rel` (relative to `root`, `/` separators) spelled as the file system spells it, as far
/// as it exists: on a file system that takes `gridfinity` for `Gridfinity`, the name on disk
/// is returned. Segments that do not exist yet stay as they were given.
fn on_disk_rel(root: &Path, rel: &str) -> String {
    let mut dir = root.to_path_buf();
    let mut out: Vec<String> = Vec::new();
    let mut segments = rel.split('/');
    for seg in segments.by_ref() {
        if dir.join(seg).symlink_metadata().is_err() {
            out.push(seg.to_string());
            break;
        }
        let name = spelling_in(&dir, seg);
        dir.push(&name);
        out.push(name);
    }
    out.extend(segments.map(str::to_string));
    out.join("/")
}

/// The name under which `dir` lists the existing entry `name`: `name` itself when the
/// listing has it, otherwise the one entry that differs from it in case only.
fn spelling_in(dir: &Path, name: &str) -> String {
    let names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    if names.iter().any(|n| n == name) {
        return name.to_string();
    }
    let lower = name.to_lowercase();
    let mut same = names.into_iter().filter(|n| n.to_lowercase() == lower);
    match (same.next(), same.next()) {
        (Some(only), None) => only,
        _ => name.to_string(),
    }
}

/// Whether a path below a root (`/` separators) is one of the app's own folders or lies in
/// one: `_Inbox`, `_Originals` and the import's staging folder directly below the root (the
/// scanner skips them, so a project put there is gone from the library, and the staging
/// folder is emptied by the next import of the same name), `.cache` and `.meshkeep` at any
/// depth. Names compare without case: on Windows and macOS `_originals` is the same folder.
fn reserved_rel(rel: &str) -> bool {
    let special = rel
        .split('/')
        .next()
        .is_some_and(|first| import::SPECIAL_DIRS.iter().any(|s| s.eq_ignore_ascii_case(first)));
    special || rel.split('/').any(|seg| scan::APP_DIRS.iter().any(|d| d.eq_ignore_ascii_case(seg)))
}

pub(crate) fn validate_dir_name(name: &str) -> Result<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(EngineError::InvalidName("name is empty".into()));
    }
    if n == "." || n == ".." {
        return Err(EngineError::InvalidName(n.into()));
    }
    if n.chars()
        .any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control())
    {
        return Err(EngineError::InvalidName(format!(
            "{n}: contains / \\ : * ? \" < > | or control characters"
        )));
    }
    if n.ends_with('.') || n.ends_with(' ') {
        return Err(EngineError::InvalidName(format!("{n}: must not end with a dot or space")));
    }
    if n.len() > 200 {
        return Err(EngineError::InvalidName("name is longer than 200 bytes".into()));
    }
    let upper = n.split('.').next().unwrap_or("").to_ascii_uppercase();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4",
        "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&upper.as_str()) {
        return Err(EngineError::InvalidName(format!("{n} is reserved on Windows")));
    }
    Ok(n.to_string())
}

fn non_empty(v: String) -> Option<String> {
    let t = v.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}
fn stamp_of(m: &std::fs::Metadata) -> SidecarStamp {
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    SidecarStamp {
        mtime_unix_nanos: mtime,
        size: m.len(),
    }
}
/// Folder in the app data dir for copies of packed entries another program opens (LIB-9).
const OPENED_DIR: &str = "opened";

/// Where `rel` of a project lives, given the project's packed archive (if any).
fn located_at(packed: Option<&str>, dir: &Path, rel: &str) -> Located {
    if let Some(archive_rel) = packed {
        if let Some(entry) = rel.strip_prefix(&format!("{archive_rel}/")) {
            return Located::Packed {
                archive: dir.join(archive_rel),
                entry: entry.to_string(),
            };
        }
    }
    Located::Disk(dir.join(rel))
}

/// Whether an offline root whose folder can be listed stays offline all the same: the folder
/// is empty and the index holds projects for it (a mount point without its share).
fn holds_offline(index: &Index, r: &LibraryRoot) -> bool {
    dir_is_empty(&r.path) && index.count(Some(&r.id)).map(|c| c.0 > 0).unwrap_or(false)
}

/// True for a folder without a single entry (and for one that cannot be listed).
fn dir_is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).map(|mut entries| entries.next().is_none()).unwrap_or(true)
}

fn located_in(p: &Project, dir: &Path, rel: &str) -> Located {
    located_at(p.packed.as_deref(), dir, rel)
}

/// `hints::detect` for a project whose files may sit inside its packed archive: readme and
/// shortcut texts are read from there too; 3MF metadata only from files on disk.
fn detect_hints(p: &Project, dir: &Path, known: &[String]) -> hints::Hints {
    hints::detect_from(
        dir.file_name().and_then(|n| n.to_str()),
        &p.files,
        known,
        &|f: &FileEntry| {
            located_in(p, dir, &f.rel_path)
                .read_head(hints::MAX_TEXT)
                .ok()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        },
        &|f: &FileEntry| match located_in(p, dir, &f.rel_path) {
            Located::Disk(path) => hints::threemf_metadata(&path),
            Located::Packed { .. } => Vec::new(),
        },
    )
}

fn new_mcp_token() -> String {
    format!("mk_{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

fn current_stamp(dir: &Path) -> Option<SidecarStamp> {
    std::fs::metadata(sidecar::sidecar_path(dir)).ok().map(|m| stamp_of(&m))
}

#[cfg(test)]
mod tests {
    use super::{validate_dir_name, Engine};
    use crate::model::{ListQuery, SyncMode};
    use std::path::Path;

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"solid x").unwrap();
    }

    /// #115: an error that named no folder (a listing that broke off somewhere in the root)
    /// keeps every project row, since any of them may lie where it happened. It does not
    /// bring back files: a project that was found was read by itself, and what its listing
    /// no longer shows is gone.
    #[test]
    fn an_error_that_names_no_folder_keeps_projects_but_not_the_files_of_those_it_read() {
        let data = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        touch(&lib.path().join("Vase/vase.stl"));
        touch(&lib.path().join("Vase/lid.stl"));
        touch(&lib.path().join("Gone/g.stl"));
        let mut engine = Engine::open(data.path()).unwrap();
        let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();

        std::fs::rename(lib.path().join("Vase/vase.stl"), lib.path().join("Vase/vase_v2.stl")).unwrap();
        std::fs::remove_file(lib.path().join("Vase/lid.stl")).unwrap();
        std::fs::remove_dir_all(lib.path().join("Gone")).unwrap();
        let job = engine.scan_job(&root.id, "manual").unwrap();
        let mut walk = job.walk(|_| {});
        walk.0.as_mut().unwrap().unread.push(String::new());
        let report = engine.finish_scan(job, walk).unwrap();

        let mut rels: Vec<String> = engine
            .list_projects(&ListQuery::default())
            .unwrap()
            .into_iter()
            .map(|p| p.rel_path)
            .collect();
        rels.sort();
        assert_eq!(rels, vec!["Gone", "Vase"], "{:?}", report.warnings);
        let vase = engine.get_project(&format!("{}:Vase", root.id)).unwrap();
        let files: Vec<&str> = vase.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(files, vec!["vase_v2.stl"]);
        assert!(vase.warnings.is_empty(), "{:?}", vase.warnings);
    }

    #[test]
    fn dir_names() {
        assert_eq!(validate_dir_name("  Arm v5 ").unwrap(), "Arm v5");
        for bad in ["", ".", "..", "a/b", "a\\b", "x:", "q?", "trailing.", "CON", "nul.txt"] {
            assert!(validate_dir_name(bad).is_err(), "{bad:?} should be rejected");
        }
    }
}
