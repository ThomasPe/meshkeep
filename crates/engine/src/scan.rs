//! Scanning a library root into projects. Read-only by contract.
//!
//! Project boundary rule (open question Q10, option c): walking top-down, the first directory
//! that directly contains a model file or a `project.yaml` is a project, and everything below it
//! belongs to that project. Directories without models of their own are just structure.
//! A `project.yaml` found deeper inside a project is a warning (nested projects are not allowed).

use crate::error::{EngineError, Result};
use crate::model::{FileEntry, FileKind, Project, SidecarState, SIDECAR_FILE_NAME};
use crate::sidecar;
use crate::threemf;
use globset::{Glob, GlobSet, GlobSetBuilder};
use std::path::{Component, Path};
use time::OffsetDateTime;
use walkdir::WalkDir;

/// Folders the app itself may create inside a project; never indexed, never a thumbnail source.
pub const APP_DIRS: &[&str] = &[".cache", ".meshkeep"];

pub const DEFAULT_IGNORE: &[&str] = &[
    ".git",
    "__MACOSX",
    ".DS_Store",
    "Thumbs.db",
    "node_modules",
    ".cache",
    ".meshkeep",
    "*.gcode",
    "*.bgcode",
    "*.tmp",
];

/// Sub-folder names that download bundles (Printables, MakerWorld, Thingiverse zips) use to
/// hold the model files next to images and a README. A folder whose models live only in such
/// children is one project, not a project per child (case-insensitive match).
pub const DEFAULT_CONTAINER_DIRS: &[&str] = &[
    "files",
    "file",
    "stl",
    "stls",
    "3mf",
    "obj",
    "models",
    "model",
    "meshes",
    "3d",
    "print files",
    "printfiles",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanOptions {
    pub ignore: Vec<String>,
    pub container_dirs: Vec<String>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        ScanOptions {
            ignore: DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect(),
            container_dirs: DEFAULT_CONTAINER_DIRS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl ScanOptions {
    pub fn is_container_name(&self, name: &str) -> bool {
        let n = name.trim().to_lowercase();
        self.container_dirs.iter().any(|c| c.trim().to_lowercase() == n)
    }
}

#[derive(Debug, Default)]
pub struct ScanOutcome {
    pub projects: Vec<Project>,
    pub files: u32,
    pub ignored: u32,
    pub warnings: Vec<String>,
    /// Folders whose listing failed, and files that could not be looked at, relative to the
    /// root (`/` separators). What lies at or below them was not seen, which is not the same
    /// as gone: the engine keeps what the index holds there, project rows and the file rows
    /// of a project that was read in part (#115, rule 3). An empty string stands for
    /// "somewhere in the root": the error named no folder, so nothing may be taken for
    /// deleted.
    pub unread: Vec<String>,
    /// Folders that are no project by what could be read of them, but would be a download
    /// bundle if a child folder that could not be listed holds models. A project the index
    /// has at such a path stays.
    pub undecided: Vec<String>,
    /// Projects (paths relative to the root) whose `project.yaml` is there but could not be
    /// opened. Their metadata was not read; what the index holds of it stays.
    pub sidecars_unread: Vec<String>,
}

impl ScanOutcome {
    /// Whether the scan could not see `rel_path` (a path relative to the root).
    pub fn left_unread(&self, rel_path: &str) -> bool {
        self.unread.iter().any(|dir| is_at_or_below(rel_path, dir))
    }

    /// Whether the scan could not tell if the folder `rel_path` is a project.
    pub fn left_undecided(&self, rel_path: &str) -> bool {
        self.undecided.iter().any(|dir| dir == rel_path)
    }

    /// Whether the scan read all of the project at `rel_path`: its sidecar, and every folder
    /// and file at or below it. What could not be read above the project, or somewhere in
    /// the root, says nothing about a project that was found: its own read names what it
    /// missed.
    pub fn read_in_full(&self, rel_path: &str) -> bool {
        !self.sidecars_unread.iter().any(|p| p == rel_path) && !self.unread.iter().any(|path| is_at_or_below(path, rel_path))
    }

    /// Whether the read of the project at `project_rel` could not see `rel_path` (relative to
    /// the root): a path inside the project is named as unread, and `rel_path` is that path
    /// or lies below it. Unlike `left_unread` this does not count what was missed outside
    /// the project. A file the project's own listing no longer shows is gone, whatever went
    /// wrong elsewhere in the root.
    pub fn left_unread_in(&self, project_rel: &str, rel_path: &str) -> bool {
        self.unread
            .iter()
            .any(|path| is_at_or_below(path, project_rel) && is_at_or_below(rel_path, path))
    }
}

/// `rel` is `dir` or lies below it; an empty `dir` is the root itself.
fn is_at_or_below(rel: &str, dir: &str) -> bool {
    dir.is_empty() || rel == dir || rel.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

pub struct IgnoreMatcher {
    set: GlobSet,
}

impl IgnoreMatcher {
    pub fn new(patterns: &[String]) -> Result<IgnoreMatcher> {
        let mut b = GlobSetBuilder::new();
        for p in patterns {
            b.add(Glob::new(p).map_err(|e| EngineError::Pattern(format!("{p}: {e}")))?);
        }
        Ok(IgnoreMatcher {
            set: b.build().map_err(|e| EngineError::Pattern(e.to_string()))?,
        })
    }
    /// Patterns match against the file/dir name and against the path relative to the root.
    pub fn is_ignored(&self, rel: &Path) -> bool {
        if let Some(name) = rel.file_name() {
            if self.set.is_match(name) {
                return true;
            }
        }
        self.set.is_match(rel)
    }
}

pub fn to_rel_string(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn modified_of(meta: &std::fs::Metadata) -> OffsetDateTime {
    meta.modified().ok().map(OffsetDateTime::from).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// What a directory directly contains, as far as the boundary rule cares.
#[derive(Debug, Default)]
struct DirShape {
    /// A model file or a `project.yaml` directly inside.
    marker: bool,
    /// Images or documents directly inside (what a download bundle carries next to `files/`).
    media: bool,
    /// Non-ignored child directories: (name, directly contains models).
    children: Vec<(String, bool)>,
    /// Child directories that could not be listed, so whether they hold models is unknown.
    unread_children: Vec<String>,
}

/// What the boundary rule says about a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    Project,
    NotProject,
    /// Not a project by what could be read, but a container-named child could not be listed
    /// and models in it would make the directory a download bundle.
    Undecided,
}

fn dir_shape(dir: &Path, ignore: &IgnoreMatcher, root: &Path, look_into_children: bool) -> std::io::Result<DirShape> {
    let mut shape = DirShape::default();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path);
        if ignore.is_ignored(rel) {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == SIDECAR_FILE_NAME {
                shape.marker = true;
                continue;
            }
            match path.extension().and_then(|e| e.to_str()).map(FileKind::from_extension) {
                Some(FileKind::Model) => shape.marker = true,
                Some(FileKind::Image) | Some(FileKind::Document) => shape.media = true,
                _ => {}
            }
        } else if ft.is_dir() && look_into_children {
            let name = entry.file_name().to_string_lossy().into_owned();
            let has_models = match dir_shape(&path, ignore, root, false) {
                Ok(child) => child.marker,
                Err(_) => {
                    shape.unread_children.push(name.clone());
                    false
                }
            };
            shape.children.push((name, has_models));
        }
    }
    Ok(shape)
}

/// The boundary rule (Q10 option c, extended): a directory is a project when it directly
/// contains a model or a sidecar, or when it is a download bundle: no models of its own, at
/// least one container-named child (`files/`, `stl/`, ...) that holds models, and either
/// media next to it or nothing but container children.
fn dir_is_project(dir: &Path, ignore: &IgnoreMatcher, root: &Path, opts: &ScanOptions) -> std::io::Result<Boundary> {
    let shape = dir_shape(dir, ignore, root, true)?;
    if shape.marker {
        return Ok(Boundary::Project);
    }
    let all_containers = shape.children.iter().all(|(n, _)| opts.is_container_name(n));
    if !(shape.media || all_containers) {
        return Ok(Boundary::NotProject);
    }
    if shape.children.iter().any(|(n, m)| *m && opts.is_container_name(n)) {
        return Ok(Boundary::Project);
    }
    // `files/` is there but cannot be listed: with models in it this is a bundle, without
    // them it is not, and nothing here can tell which
    if shape.unread_children.iter().any(|n| opts.is_container_name(n)) {
        return Ok(Boundary::Undecided);
    }
    Ok(Boundary::NotProject)
}

/// What the boundary rule says about `dir`, for a caller that must not take "could not be
/// told" for "no": an error is a listing that failed, `Undecided` a child that could not be
/// listed. Neither says the project is gone (rule 3).
pub fn project_boundary(dir: &Path, ignore: &IgnoreMatcher, root: &Path, opts: &ScanOptions) -> std::io::Result<Boundary> {
    dir_is_project(dir, ignore, root, opts)
}

/// Whether `dir` qualifies as a project under the boundary rule, as far as it can be read:
/// "could not be told" counts as no. For a folder that has to be a project for certain (the
/// result of an import); a project the index holds is asked through `project_boundary`.
pub fn is_project_dir(dir: &Path, ignore: &IgnoreMatcher, root: &Path, opts: &ScanOptions) -> bool {
    matches!(dir_is_project(dir, ignore, root, opts), Ok(Boundary::Project))
}

/// Collects every file beneath `project_dir` into a project. Does not write anything.
pub fn read_project(root_id: &str, root: &Path, project_dir: &Path, ignore: &IgnoreMatcher, out: &mut ScanOutcome) -> Result<Project> {
    let rel_dir = project_dir.strip_prefix(root).unwrap_or(Path::new(""));
    let rel_path = to_rel_string(rel_dir);
    let mut files = Vec::new();
    let mut warnings = Vec::new();
    let mut total = 0u64;
    let mut newest = OffsetDateTime::UNIX_EPOCH;
    let mut walker = WalkDir::new(project_dir).follow_links(false).sort_by_file_name().into_iter();
    while let Some(entry) = walker.next() {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                // a folder that could not be opened is named; an error in the middle of a
                // listing names nothing, so the whole project counts as read in part
                let unread = e.path().unwrap_or(project_dir);
                note_unread(out, to_rel_string(unread.strip_prefix(root).unwrap_or(unread)));
                warnings.push(format!("unreadable entry: {e}"));
                continue;
            }
        };
        let path = entry.path();
        if path == project_dir {
            continue;
        }
        let rel_root = path.strip_prefix(root).unwrap_or(path);
        // The app's own folders inside a project are skipped whatever the ignore patterns say,
        // otherwise a cached preview would become the project's first image.
        let app_owned = entry.depth() == 1 && APP_DIRS.iter().any(|d| entry.file_name() == *d);
        if app_owned || ignore.is_ignored(rel_root) {
            out.ignored += 1;
            if entry.file_type().is_dir() {
                walker.skip_current_dir();
            }
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel_in_project = to_rel_string(path.strip_prefix(project_dir).unwrap_or(path));
        if name == SIDECAR_FILE_NAME {
            if entry.depth() > 1 {
                warnings.push(format!("nested project.yaml ignored: {rel_in_project}"));
            }
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                note_unread(out, to_rel_string(rel_root));
                warnings.push(format!("{rel_in_project}: {e}"));
                continue;
            }
        };
        let kind = path
            .extension()
            .and_then(|e| e.to_str())
            .map(FileKind::from_extension)
            .unwrap_or(FileKind::Other);
        let modified = modified_of(&meta);
        if modified > newest {
            newest = modified;
        }
        total += meta.len();
        let (slicer, embedded_thumbnail) = if kind == FileKind::Model && name.to_ascii_lowercase().ends_with(".3mf") {
            match threemf::inspect(path) {
                Ok(info) => (info.slicer, info.thumbnail_entry.is_some()),
                Err(e) => {
                    warnings.push(format!("{rel_in_project}: not a readable 3MF ({e})"));
                    (None, false)
                }
            }
        } else {
            (None, false)
        };
        files.push(FileEntry {
            rel_path: rel_in_project,
            name,
            kind,
            size: meta.len(),
            modified,
            slicer,
            embedded_thumbnail,
        });
    }
    out.files += files.len() as u32;

    let dir_name = project_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.to_string_lossy().into_owned());
    let (sidecar, state) = match sidecar::read(project_dir) {
        Ok(Some((sc, _))) => (Some(sc), SidecarState::Ok),
        Ok(None) => (None, SidecarState::Missing),
        Err(EngineError::SidecarInvalid(msg)) => {
            warnings.push(format!("project.yaml could not be parsed: {msg}"));
            (None, SidecarState::Malformed(msg))
        }
        // A sidecar another program holds open, or one the account may not read: the project
        // is still there. One such file must not stop the scan of every other project (#116).
        Err(e) => {
            let msg = format!("project.yaml could not be read: {e}");
            warnings.push(msg.clone());
            out.sidecars_unread.push(rel_path.clone());
            (None, SidecarState::Malformed(msg))
        }
    };
    // The picture "use this view as preview" saves under `.meshkeep` is indexed only while the
    // sidecar points at it, so it can be the thumbnail source like any other image (VIEW-4).
    if let Some(rel) = sidecar.as_ref().and_then(|s| s.thumbnail.as_deref()) {
        let rel = rel.trim().trim_start_matches("./");
        let inside_app_dir = rel.starts_with(".meshkeep/") && !rel.contains("..") && !files.iter().any(|f| f.rel_path == rel);
        if inside_app_dir && FileKind::from_extension(rel.rsplit('.').next().unwrap_or("")) == FileKind::Image {
            if let Ok(meta) = std::fs::metadata(project_dir.join(rel)) {
                if meta.is_file() {
                    total += meta.len();
                    files.push(FileEntry {
                        rel_path: rel.to_string(),
                        name: rel.rsplit('/').next().unwrap_or(rel).to_string(),
                        kind: FileKind::Image,
                        size: meta.len(),
                        modified: modified_of(&meta),
                        slicer: None,
                        embedded_thumbnail: false,
                    });
                }
            }
        }
    }
    // A packed project names its archive in the sidecar. The entries are added by the engine
    // (it remembers the listing while the archive is unchanged); here only the name is checked.
    let packed = sidecar.as_ref().and_then(|s| s.packed.as_deref()).and_then(|rel| {
        let rel = rel.trim().trim_start_matches("./").replace('\\', "/");
        let ok =
            !rel.is_empty() && crate::packed::is_zip_name(&rel) && Path::new(&rel).components().all(|c| matches!(c, Component::Normal(_)));
        if !ok {
            warnings.push(format!("packed: \"{rel}\" is not a zip inside the project folder"));
            return None;
        }
        if !files.iter().any(|f| f.rel_path == rel) {
            warnings.push(format!("packed archive {rel} is missing"));
        }
        Some(rel)
    });
    let md = sidecar.as_ref().map(|s| s.metadata.clone()).unwrap_or_default();
    let pr = sidecar.as_ref().map(|s| s.printing.clone()).unwrap_or_default();
    let model_count = files.iter().filter(|f| f.kind == FileKind::Model).count() as u32;
    let dir_meta = std::fs::metadata(project_dir).ok();
    if newest == OffsetDateTime::UNIX_EPOCH {
        if let Some(m) = &dir_meta {
            newest = modified_of(m);
        }
    }
    // "Added" is when the directory appeared: creation time where the file system has one
    // (NTFS, APFS), otherwise the directory's own mtime.
    let added = dir_meta
        .as_ref()
        .and_then(|m| m.created().ok().map(OffsetDateTime::from).or_else(|| Some(modified_of(m))))
        .unwrap_or(newest);
    let slicer = files.iter().find_map(|f| f.slicer.clone());
    Ok(Project {
        id: Project::make_id(root_id, &rel_path),
        root_id: root_id.to_string(),
        rel_path,
        title: md.title.filter(|t| !t.trim().is_empty()).unwrap_or(dir_name),
        creator: md.creator,
        license: md.license,
        source_url: md.source_url,
        description: md.description,
        tags: md.tags,
        material: pr.recommended_material,
        supports_required: pr.supports_required,
        notes: pr.notes,
        thumbnail: sidecar.as_ref().and_then(|s| s.thumbnail.clone()),
        files,
        total_bytes: total,
        model_count,
        modified: newest,
        sidecar: state,
        sidecar_stamp: None,
        warnings,
        offline: false,
        favorite: false,
        added,
        thumb: None,
        slicer,
        packed,
    })
}

/// Scans a whole root. Never writes.
pub fn scan_root(root_id: &str, root: &Path, opts: &ScanOptions, mut progress: impl FnMut(u32)) -> Result<ScanOutcome> {
    if !root.is_dir() {
        return Err(EngineError::RootOffline(root.to_path_buf()));
    }
    let ignore = IgnoreMatcher::new(&opts.ignore)?;
    let mut out = ScanOutcome::default();
    let mut walker = WalkDir::new(root).follow_links(false).sort_by_file_name().into_iter();
    while let Some(entry) = walker.next() {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                // The root itself cannot be listed (no permission, a share that dropped after
                // the check above): that is an offline root, not an empty one.
                if e.depth() == 0 {
                    return Err(EngineError::RootOffline(root.to_path_buf()));
                }
                // A folder that could not be opened is named; an error in the middle of a
                // listing names nothing, so the whole root counts as not fully read.
                let unread = e
                    .path()
                    .map(|p| to_rel_string(p.strip_prefix(root).unwrap_or(p)))
                    .unwrap_or_default();
                out.warnings.push(format!("unreadable entry: {e}"));
                note_unread(&mut out, unread);
                continue;
            }
        };
        if !entry.file_type().is_dir() {
            continue;
        }
        let dir = entry.path();
        let rel = dir.strip_prefix(root).unwrap_or(dir);
        if dir != root && ignore.is_ignored(rel) {
            out.ignored += 1;
            walker.skip_current_dir();
            continue;
        }
        // `_Inbox` and `_Originals` directly below the root are the app's own folders, not projects.
        if entry.depth() == 1 && crate::import::SPECIAL_DIRS.iter().any(|s| rel.as_os_str().eq_ignore_ascii_case(s)) {
            walker.skip_current_dir();
            continue;
        }
        let is_project = match dir_is_project(dir, &ignore, root, opts) {
            Ok(Boundary::Project) => true,
            Ok(Boundary::NotProject) => false,
            // the walk goes on below: the child that could not be listed is named there
            Ok(Boundary::Undecided) => {
                out.undecided.push(to_rel_string(rel));
                false
            }
            Err(e) => {
                if dir == root {
                    return Err(EngineError::RootOffline(root.to_path_buf()));
                }
                out.warnings.push(format!("{}: {e}", to_rel_string(rel)));
                note_unread(&mut out, to_rel_string(rel));
                false
            }
        };
        if is_project {
            let project = read_project(root_id, root, dir, &ignore, &mut out)?;
            out.warnings
                .extend(project.warnings.iter().map(|w| format!("{}: {w}", project.rel_path)));
            out.projects.push(project);
            progress(out.projects.len() as u32);
            walker.skip_current_dir();
        }
    }
    Ok(out)
}

fn note_unread(out: &mut ScanOutcome, rel: String) {
    if !out.unread.contains(&rel) {
        out.unread.push(rel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn touch(p: &Path, bytes: usize) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![0u8; bytes]).unwrap();
    }

    #[test]
    fn project_boundaries_follow_the_heuristic() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        touch(&r.join("Gridfinity/Bins/bin_1x1.stl"), 10);
        touch(&r.join("Gridfinity/Bins/bin_1x2.stl"), 10);
        touch(&r.join("Gridfinity/Lids/lid.stl"), 10);
        touch(&r.join("Robotics/Arm v4/base.stl"), 10);
        touch(&r.join("Robotics/Arm v4/stl/forearm.stl"), 10);
        touch(&r.join("Robotics/Arm v4/stl/project.yaml"), 5); // nested -> warning, same project
        touch(&r.join("Robotics/Arm v4/firmware.zip"), 10);
        touch(&r.join("Robotics/Arm v4/.git/HEAD"), 1); // ignored
        touch(&r.join("Props/empty-but-sidecar/project.yaml"), 0);
        fs::write(r.join("Props/empty-but-sidecar/project.yaml"), "metadata:\n  title: Only sidecar\n").unwrap();
        touch(&r.join("Docs/readme.txt"), 3); // not a project
        touch(&r.join("Robotics/Arm v4/print.gcode"), 3); // ignored by pattern

        let out = scan_root("r1", r, &ScanOptions::default(), |_| {}).unwrap();
        let mut names: Vec<_> = out.projects.iter().map(|p| p.rel_path.clone()).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["Gridfinity/Bins", "Gridfinity/Lids", "Props/empty-but-sidecar", "Robotics/Arm v4"]
        );
        let arm = out.projects.iter().find(|p| p.rel_path == "Robotics/Arm v4").unwrap();
        assert_eq!(arm.model_count, 2, "{:?}", arm.files);
        assert!(arm.files.iter().any(|f| f.kind == FileKind::Attachment));
        assert!(!arm.files.iter().any(|f| f.name == "print.gcode"));
        assert!(!arm.files.iter().any(|f| f.rel_path.starts_with(".git")));
        assert!(arm.warnings.iter().any(|w| w.contains("nested project.yaml")), "{:?}", arm.warnings);
        let only = out.projects.iter().find(|p| p.rel_path == "Props/empty-but-sidecar").unwrap();
        assert_eq!(only.title, "Only sidecar");
        assert_eq!(only.sidecar, SidecarState::Ok);
        assert_eq!(arm.sidecar, SidecarState::Missing);
        assert_eq!(arm.title, "Arm v4");
        assert!(arm.added != OffsetDateTime::UNIX_EPOCH);
    }

    #[test]
    fn slicer_3mf_is_detected_and_bad_3mf_is_a_warning() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        touch(&r.join("P/part.stl"), 10);
        crate::threemf::tests::write_3mf(
            &r.join("P/plate.3mf"),
            &[
                ("Metadata/Slic3r_PE.config", b"x"),
                ("Metadata/thumbnail.png", crate::threemf::tests::TINY_PNG),
            ],
        );
        touch(&r.join("P/broken.3mf"), 20);
        let out = scan_root("r1", r, &ScanOptions::default(), |_| {}).unwrap();
        let p = &out.projects[0];
        assert_eq!(p.slicer.as_deref(), Some("PrusaSlicer"));
        let plate = p.files.iter().find(|f| f.name == "plate.3mf").unwrap();
        assert!(plate.embedded_thumbnail);
        assert_eq!(p.model_count, 3);
        assert!(p.warnings.iter().any(|w| w.contains("broken.3mf")), "{:?}", p.warnings);
    }

    #[test]
    fn download_bundles_are_one_project() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        // Printables-style: README + images at the top, models in files/
        touch(&r.join("Cable Organizer/README.md"), 3);
        touch(&r.join("Cable Organizer/images/photo.jpg"), 3);
        touch(&r.join("Cable Organizer/photo.jpg"), 3);
        touch(&r.join("Cable Organizer/files/body.stl"), 10);
        touch(&r.join("Cable Organizer/files/lid.stl"), 10);
        // bare bundle: nothing but a container folder
        touch(&r.join("Bare/STL/part.stl"), 10);
        // a plain category folder with real sub-projects stays a category
        touch(&r.join("Gridfinity/notes.txt"), 3);
        touch(&r.join("Gridfinity/Bins/bin.stl"), 10);
        touch(&r.join("Gridfinity/Lids/lid.stl"), 10);
        // media next to a non-container child: still a category
        touch(&r.join("Mixed/cover.png"), 3);
        touch(&r.join("Mixed/Arm/arm.stl"), 10);

        let out = scan_root("r1", r, &ScanOptions::default(), |_| {}).unwrap();
        let mut names: Vec<_> = out.projects.iter().map(|p| p.rel_path.clone()).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["Bare", "Cable Organizer", "Gridfinity/Bins", "Gridfinity/Lids", "Mixed/Arm"]
        );
        let bundle = out.projects.iter().find(|p| p.rel_path == "Cable Organizer").unwrap();
        assert_eq!(bundle.title, "Cable Organizer");
        assert_eq!(bundle.model_count, 2);
        assert_eq!(bundle.files.len(), 5);
        assert!(bundle.files.iter().any(|f| f.rel_path == "files/body.stl"));

        // the list is configurable
        let opts = ScanOptions {
            container_dirs: vec![],
            ..Default::default()
        };
        let out = scan_root("r1", r, &opts, |_| {}).unwrap();
        assert!(out.projects.iter().any(|p| p.rel_path == "Cable Organizer/files"));
    }

    #[test]
    fn inbox_and_originals_are_not_projects() {
        let t = tempfile::tempdir().unwrap();
        touch(&t.path().join("_Inbox/loose.stl"), 10);
        touch(&t.path().join("_Originals/old.zip"), 10);
        touch(&t.path().join("Real/part.stl"), 10);
        let out = scan_root("r1", t.path(), &ScanOptions::default(), |_| {}).unwrap();
        assert_eq!(out.projects.iter().map(|p| p.rel_path.as_str()).collect::<Vec<_>>(), vec!["Real"]);
    }

    #[test]
    fn root_with_loose_models_is_itself_a_project() {
        let t = tempfile::tempdir().unwrap();
        touch(&t.path().join("loose.stl"), 10);
        touch(&t.path().join("Sub/other.stl"), 10);
        let out = scan_root("r1", t.path(), &ScanOptions::default(), |_| {}).unwrap();
        assert_eq!(out.projects.len(), 1);
        assert_eq!(out.projects[0].rel_path, "");
        assert_eq!(out.projects[0].files.len(), 2);
    }

    #[test]
    fn malformed_sidecar_is_a_warning() {
        let t = tempfile::tempdir().unwrap();
        touch(&t.path().join("P/a.stl"), 1);
        fs::write(t.path().join("P/project.yaml"), "metadata: [oops").unwrap();
        let out = scan_root("r1", t.path(), &ScanOptions::default(), |_| {}).unwrap();
        assert!(matches!(out.projects[0].sidecar, SidecarState::Malformed(_)));
        assert_eq!(out.projects[0].title, "P");
    }

    /// #116: Notepad saves "Unicode" as UTF-16 and "ANSI" as the local code page. Such a file
    /// is a sidecar that does not parse; as a read error it stopped the scan of the root.
    #[test]
    fn a_sidecar_that_is_not_utf8_is_malformed_and_the_scan_goes_on() {
        let t = tempfile::tempdir().unwrap();
        touch(&t.path().join("Ansi/a.stl"), 1);
        touch(&t.path().join("Other/o.stl"), 1);
        touch(&t.path().join("Utf16/u.stl"), 1);
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "metadata:\n  title: D\u{fc}se\n".encode_utf16() {
            utf16.extend(unit.to_le_bytes());
        }
        fs::write(t.path().join("Utf16/project.yaml"), utf16).unwrap();
        fs::write(t.path().join("Ansi/project.yaml"), b"metadata:\n  title: D\xFCse\n").unwrap();

        let out = scan_root("r1", t.path(), &ScanOptions::default(), |_| {}).unwrap();
        let names: Vec<_> = out.projects.iter().map(|p| p.rel_path.as_str()).collect();
        assert_eq!(names, vec!["Ansi", "Other", "Utf16"]);
        for bad in ["Ansi", "Utf16"] {
            let p = out.projects.iter().find(|p| p.rel_path == bad).unwrap();
            assert!(
                matches!(&p.sidecar, SidecarState::Malformed(m) if m.contains("UTF-8")),
                "{:?}",
                p.sidecar
            );
            assert_eq!(p.title, bad, "the folder name stands in");
            assert!(
                out.warnings
                    .iter()
                    .any(|w| w.starts_with(&format!("{bad}: project.yaml could not be parsed"))),
                "{:?}",
                out.warnings
            );
        }
        assert_eq!(out.projects[1].sidecar, SidecarState::Missing);
        assert!(out.unread.is_empty());
    }

    /// #116: a sidecar that is there but cannot be read (held open by another program; here
    /// a folder of that name) belongs to a project that is still there.
    #[test]
    fn a_sidecar_that_cannot_be_read_is_a_warning() {
        let t = tempfile::tempdir().unwrap();
        touch(&t.path().join("P/a.stl"), 1);
        touch(&t.path().join("Q/b.stl"), 1);
        fs::create_dir_all(t.path().join("P/project.yaml")).unwrap();
        let out = scan_root("r1", t.path(), &ScanOptions::default(), |_| {}).unwrap();
        assert_eq!(out.projects.len(), 2);
        assert!(
            matches!(&out.projects[0].sidecar, SidecarState::Malformed(m) if m.contains("could not be read")),
            "{:?}",
            out.projects[0].sidecar
        );
        assert_eq!(out.projects[0].model_count, 1);
        assert_eq!(out.projects[1].sidecar, SidecarState::Missing);
    }

    #[test]
    fn unread_folders_cover_what_lies_below_them() {
        let out = ScanOutcome {
            unread: vec!["Locked".into(), "Deep/Down".into()],
            ..Default::default()
        };
        assert!(out.left_unread("Locked"));
        assert!(out.left_unread("Locked/Bins"));
        assert!(out.left_unread("Deep/Down/Further/In"));
        assert!(!out.left_unread("Locked Up"), "a name that only starts the same");
        assert!(!out.left_unread("Deep"));
        assert!(!out.left_unread("Open/Locked"));
        assert!(!ScanOutcome::default().left_unread("Anything"));
        // an error that named no folder: nothing may be taken for deleted
        let anywhere = ScanOutcome {
            unread: vec![String::new()],
            ..Default::default()
        };
        assert!(anywhere.left_unread("Anything/At/All"));
        assert!(anywhere.left_unread(""));
    }

    #[test]
    fn a_project_is_read_in_full_unless_something_in_it_was_not() {
        let out = ScanOutcome {
            unread: vec!["Kit/models".into(), "Locked".into(), "Solo/part.stl".into()],
            sidecars_unread: vec!["Named".into()],
            ..Default::default()
        };
        assert!(!out.read_in_full("Kit"), "a folder inside it");
        assert!(!out.read_in_full("Locked"), "the project folder itself");
        assert!(!out.read_in_full("Solo"), "one of its files");
        assert!(!out.read_in_full("Named"), "its sidecar");
        assert!(!out.read_in_full(""), "the root as a project holds all of them");
        assert!(out.read_in_full("Open"));
        assert!(out.read_in_full("Kit 2"), "a name that only starts the same");
        // a project that was found below a folder with a failed listing was read by itself
        assert!(out.read_in_full("Locked/Deep"), "a folder above it");
        assert!(out.left_unread("Solo/part.stl"));
        assert!(!out.left_unread("Solo/other.stl"));

        // inside a project only what that project's read named counts
        assert!(out.left_unread_in("Kit", "Kit/models"));
        assert!(out.left_unread_in("Kit", "Kit/models/deep/a.stl"));
        assert!(!out.left_unread_in("Kit", "Kit/base.stl"));
        assert!(out.left_unread_in("Solo", "Solo/part.stl"));
        assert!(!out.left_unread_in("Solo", "Solo/other.stl"));
        assert!(out.left_unread_in("", "Kit/models/a.stl"), "the root as a project");
        assert!(
            !out.left_unread_in("Locked/Deep", "Locked/Deep/a.stl"),
            "unread above the project, not in it"
        );
        assert!(out.left_unread_in("Locked", "Locked/a.stl"), "the whole project");

        // An error that named no folder: no project row may be taken for deleted, but a
        // project that was found and read knows its own files.
        let anywhere = ScanOutcome {
            unread: vec![String::new()],
            ..Default::default()
        };
        assert!(anywhere.left_unread("Open"));
        assert!(anywhere.read_in_full("Open"));
        assert!(!anywhere.left_unread_in("Open", "Open/gone.stl"));
        assert!(!anywhere.read_in_full(""), "the root as a project is where it happened");
        assert!(anywhere.left_unread_in("", "gone.stl"));
        assert!(ScanOutcome::default().read_in_full("Open"));
    }

    #[test]
    fn missing_root_is_offline() {
        let err = scan_root("r1", Path::new("/definitely/not/here"), &ScanOptions::default(), |_| {}).unwrap_err();
        assert!(matches!(err, EngineError::RootOffline(_)));
    }
}
