//! SQLite cache of everything the scanner found, with FTS5 search. Disposable by design:
//! `Index::rebuild_root` replaces a root's rows wholesale from a scan, and a schema bump
//! drops and recreates everything (the next scan refills it).
//!
//! The tables that are *not* rebuilt from a scan are `thumbs` and `file_thumbs`: they
//! remember which cached PNG belongs to which project (or to which model file of it) and
//! from which source file state it was made.

use crate::error::{EngineError, Result};
use crate::model::{
    FacetCount, Facets, FileEntry, FileKind, FileThumb, FolderNode, ListQuery, MissingField, Project, ProjectSummary, SidecarState,
    SortKey, TagCount, ThumbJob, ThumbSource, ThumbStats,
};
use crate::thumbs;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

pub struct Index {
    conn: Connection,
    /// Counts the writes to project rows since the index was opened. A scan that read the
    /// disk without the engine lock compares it to know whether its picture is still current.
    revision: u64,
}

const SCHEMA_VERSION: i64 = 6;

/// (project id, rel path) -> (size, modified, sha256), see `Index::file_hashes`.
pub type HashCache = HashMap<(String, String), (u64, String, String)>;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS projects (
  id TEXT PRIMARY KEY, root_id TEXT NOT NULL, rel_path TEXT NOT NULL, title TEXT NOT NULL,
  creator TEXT, license TEXT, source_url TEXT, description TEXT, material TEXT, supports_required INTEGER,
  thumbnail TEXT, total_bytes INTEGER NOT NULL, file_count INTEGER NOT NULL, model_count INTEGER NOT NULL,
  modified TEXT NOT NULL, added TEXT NOT NULL, sidecar_state TEXT NOT NULL, sidecar_message TEXT, warnings TEXT NOT NULL,
  offline INTEGER NOT NULL DEFAULT 0, favorite INTEGER NOT NULL DEFAULT 0, slicer TEXT,
  thumb_source TEXT, thumb_kind TEXT, packed TEXT
);
CREATE INDEX IF NOT EXISTS projects_root ON projects(root_id, rel_path);
CREATE INDEX IF NOT EXISTS projects_added ON projects(added);
CREATE TABLE IF NOT EXISTS files (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  rel_path TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL, size INTEGER NOT NULL, modified TEXT NOT NULL,
  slicer TEXT, embedded_thumbnail INTEGER NOT NULL DEFAULT 0, ext TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (project_id, rel_path)
);
CREATE INDEX IF NOT EXISTS files_ext ON files(ext);
CREATE TABLE IF NOT EXISTS tags (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, tag TEXT NOT NULL, PRIMARY KEY (project_id, tag)
);
CREATE INDEX IF NOT EXISTS tags_tag ON tags(tag);
CREATE VIRTUAL TABLE IF NOT EXISTS projects_fts USING fts5(id UNINDEXED, title, creator, description, tags, filenames, tokenize='unicode61 remove_diacritics 2');
CREATE TABLE IF NOT EXISTS thumbs (
  project_id TEXT PRIMARY KEY, source_rel TEXT NOT NULL, source_size INTEGER NOT NULL, source_mtime TEXT NOT NULL,
  key TEXT, error TEXT, updated TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS file_thumbs (
  project_id TEXT NOT NULL, rel_path TEXT NOT NULL, source_size INTEGER NOT NULL, source_mtime TEXT NOT NULL,
  key TEXT, error TEXT, updated TEXT NOT NULL,
  PRIMARY KEY (project_id, rel_path)
);
CREATE TABLE IF NOT EXISTS file_hashes (
  project_id TEXT NOT NULL, rel_path TEXT NOT NULL, size INTEGER NOT NULL, modified TEXT NOT NULL, sha256 TEXT NOT NULL,
  PRIMARY KEY (project_id, rel_path)
);
"#;

const DROP: &str = r#"
DROP TABLE IF EXISTS projects_fts; DROP TABLE IF EXISTS tags; DROP TABLE IF EXISTS files;
DROP TABLE IF EXISTS projects; DROP TABLE IF EXISTS thumbs; DROP TABLE IF EXISTS meta; DROP TABLE IF EXISTS file_hashes;
DROP TABLE IF EXISTS file_thumbs;
"#;

/// The thumbnail is current when its source file still has the recorded size and mtime.
const THUMB_JOIN: &str =
    " LEFT JOIN thumbs t ON t.project_id = p.id LEFT JOIN files sf ON sf.project_id = p.id AND sf.rel_path = p.thumb_source";
const THUMB_VALID: &str = "(t.source_rel = p.thumb_source AND sf.size = t.source_size AND sf.modified = t.source_mtime)";

fn ts(t: &OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_default()
}
fn parse_ts(s: &str) -> OffsetDateTime {
    OffsetDateTime::parse(s, &Rfc3339).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}
fn ext_of(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => ext.to_ascii_lowercase(),
        _ => String::new(),
    }
}
fn kind_str(k: FileKind) -> &'static str {
    match k {
        FileKind::Model => "model",
        FileKind::Image => "image",
        FileKind::Document => "document",
        FileKind::Attachment => "attachment",
        FileKind::Other => "other",
    }
}
fn kind_parse(s: &str) -> FileKind {
    match s {
        "model" => FileKind::Model,
        "image" => FileKind::Image,
        "document" => FileKind::Document,
        "attachment" => FileKind::Attachment,
        _ => FileKind::Other,
    }
}
fn thumb_kind_str(k: ThumbSource) -> &'static str {
    match k {
        ThumbSource::Render => "render",
        ThumbSource::Image => "image",
        ThumbSource::Embedded => "embedded",
    }
}
fn thumb_kind_parse(s: &str) -> ThumbSource {
    match s {
        "image" => ThumbSource::Image,
        "embedded" => ThumbSource::Embedded,
        _ => ThumbSource::Render,
    }
}

/// Whether an error from opening the index means the file itself is no good (not a database,
/// corrupt, a schema that statements fail on), as opposed to one that is in use, read-only or
/// on a disk that is full or gone.
fn is_damage(e: &EngineError) -> bool {
    use rusqlite::ErrorCode::*;
    match e {
        EngineError::Index(rusqlite::Error::SqliteFailure(err, _)) => !matches!(
            err.code,
            DatabaseBusy
                | DatabaseLocked
                | PermissionDenied
                | ReadOnly
                | SystemIoFailure
                | DiskFull
                | CannotOpen
                | OutOfMemory
                | OperationInterrupted
                | FileLockingProtocolFailed
                | NoLargeFileSupport
        ),
        // a value of the wrong type where the schema or its version was read
        EngineError::Index(_) => true,
        _ => false,
    }
}

/// Size and time of an indexed model file, as a per-file preview is recorded against.
#[derive(Debug, Clone)]
pub struct FileState {
    pub size: u64,
    pub modified: String,
    /// A 3MF on disk with a picture inside.
    pub embedded: bool,
}

/// Source file state a thumbnail was (or would be) made from.
#[derive(Debug, Clone)]
pub struct ThumbSourceState {
    pub rel_path: String,
    pub source: ThumbSource,
    pub size: u64,
    pub modified: String,
}

impl Index {
    pub fn open(path: &Path) -> Result<Index> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// `open` for the app's own index file, which is a cache: a file that is damaged or stuck
    /// in a half-done migration is deleted and made again, empty, and the answer says so
    /// (`true`), so the caller reads the library anew. It used to stop the app from starting
    /// (#135). A file that is merely in use or cannot be written is not touched; that error
    /// comes back as it is.
    pub fn open_or_rebuild(path: &Path) -> Result<(Index, bool)> {
        // A file can open and still be damaged: the schema page is whole, a page of `files` or
        // `projects` is not, and the first list query fails with "database disk image is
        // malformed" on a start that looked fine. So the pages are read once here.
        let failed = match Self::open(path).and_then(|index| index.check().map(|()| index)) {
            Ok(index) => return Ok((index, false)),
            Err(e) if is_damage(&e) => e,
            Err(e) => return Err(e),
        };
        tracing::warn!("index {} cannot be used ({failed}); building it again", path.display());
        // it cannot be replaced either: the first error is the one that says why
        if Self::discard(path).is_err() {
            return Err(failed);
        }
        Ok((Self::open(path)?, true))
    }

    /// Deletes an index file with what SQLite keeps next to it. The index is a cache: the
    /// next `open` makes an empty one and a scan fills it.
    pub fn discard(path: &Path) -> Result<()> {
        for suffix in ["", "-wal", "-shm"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            let file = std::path::PathBuf::from(name);
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(EngineError::Io { path: file, source: e }),
            }
        }
        Ok(())
    }
    pub fn open_in_memory() -> Result<Index> {
        Self::init(Connection::open_in_memory()?)
    }

    /// Reads every page of the file and says whether the tables and their indexes hold
    /// together (`PRAGMA quick_check`). An error that `is_damage` knows when they do not.
    fn check(&self) -> Result<()> {
        let verdict: String = self.conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        if verdict == "ok" {
            return Ok(());
        }
        Err(EngineError::Index(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some(verdict),
        )))
    }
    fn init(conn: Connection) -> Result<Index> {
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
        // One transaction for the whole step, the version number included: a crash in the
        // middle leaves the file as it was. Without it the v2 step could stop after its ALTER
        // TABLE, and every later start failed on "duplicate column" (#135).
        let tx = conn.unchecked_transaction()?;
        Self::migrate(&tx)?;
        tx.commit()?;
        Ok(Index { conn, revision: 0 })
    }

    fn migrate(conn: &Connection) -> Result<()> {
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 2 {
            // v2 -> v3 adds files.ext; migrate in place so cached thumbnails survive.
            conn.execute_batch("ALTER TABLE files ADD COLUMN ext TEXT NOT NULL DEFAULT '';")?;
            let rows: Vec<(String, String, String)> = conn
                .prepare("SELECT project_id, rel_path, name FROM files")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (pid, rel, name) in rows {
                conn.execute(
                    "UPDATE files SET ext = ?3 WHERE project_id = ?1 AND rel_path = ?2",
                    params![pid, rel, ext_of(&name)],
                )?;
            }
        } else if !(3..=SCHEMA_VERSION).contains(&version) {
            // v3 -> v4 only adds file_hashes (created below); anything older or unknown starts over
            conn.execute_batch(DROP)?;
        }
        // Version 5 was given out twice, by two changes that were developed side by side: one
        // added projects.packed (LIB-9), the other re-extracts embedded 3MF previews. A v5
        // database carries one of the two, so both steps run for everything before v6. Both
        // are safe to repeat and work in place, so cached thumbnails survive.
        if (2..=5).contains(&version) {
            let has: bool = conn
                .query_row("SELECT 1 FROM pragma_table_info('projects') WHERE name = 'packed'", [], |_| Ok(()))
                .optional()?
                .is_some();
            if !has {
                conn.execute_batch("ALTER TABLE projects ADD COLUMN packed TEXT;")?;
            }
        }
        conn.execute_batch(SCHEMA)?;
        if (2..=5).contains(&version) {
            // A 3MF's embedded preview is now the model page's cover where the file carries
            // one. Previews extracted before that are forgotten, so they are extracted again.
            conn.execute_batch("DELETE FROM thumbs WHERE project_id IN (SELECT id FROM projects WHERE thumb_kind = 'embedded');")?;
        }
        // Which roots a scan has read into this file is kept in `meta` (`mark_root_scanned`).
        // An index from before that knows it by its rows: a root with projects was read.
        let seeded: bool = conn
            .query_row("SELECT 1 FROM meta WHERE key = 'scan_marks'", [], |_| Ok(()))
            .optional()?
            .is_some();
        if !seeded {
            conn.execute_batch(
                "INSERT OR IGNORE INTO meta (key, value) SELECT DISTINCT 'scanned:' || root_id, '1' FROM projects;
                 INSERT OR IGNORE INTO meta (key, value) VALUES ('scan_marks', '1');",
            )?;
        }
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        Ok(())
    }

    /// Records that a scan has read `root_id` into this index. A root without the mark has
    /// never been read into it (a new or rebuilt index, a scan that did not finish), and the
    /// next start reads it whatever its sync mode (`Engine::roots_to_catch_up`).
    pub fn mark_root_scanned(&mut self, root_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('scanned:' || ?1, '1')",
            params![root_id],
        )?;
        Ok(())
    }

    /// Whether `mark_root_scanned` was called for `root_id` on this index file.
    pub fn root_scanned(&self, root_id: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT 1 FROM meta WHERE key = 'scanned:' || ?1", params![root_id], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// See the `revision` field: changes whenever project rows are written.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Replaces all rows of a root with the given projects, in one transaction.
    pub fn rebuild_root(&mut self, root_id: &str, projects: &[Project]) -> Result<()> {
        self.rebuild_root_keeping(root_id, projects, |_| false).map(|_| ())
    }

    /// Like `rebuild_root` for a scan that could not read all of the root: a row the scan
    /// did not return stays when `keep(rel_path)` says the scan could not see it. Returns
    /// how many rows were kept that way.
    pub fn rebuild_root_keeping(&mut self, root_id: &str, projects: &[Project], keep: impl Fn(&str) -> bool) -> Result<u32> {
        self.revision += 1;
        let tx = self.conn.transaction()?;
        let found: std::collections::HashSet<&str> = projects.iter().map(|p| p.id.as_str()).collect();
        let rows: Vec<(String, String)> = {
            let mut stmt = tx.prepare("SELECT id, rel_path FROM projects WHERE root_id = ?1")?;
            let rows = stmt.query_map(params![root_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let kept: Vec<&str> = rows
            .iter()
            .filter(|(id, rel_path)| !found.contains(id.as_str()) && keep(rel_path))
            .map(|(id, _)| id.as_str())
            .collect();
        // `projects_fts.id` has no index, so every statement on it reads the whole table:
        // one statement for all rows, never one per project.
        if kept.is_empty() {
            tx.execute(
                "DELETE FROM projects_fts WHERE id IN (SELECT id FROM projects WHERE root_id = ?1)",
                params![root_id],
            )?;
            tx.execute("DELETE FROM projects WHERE root_id = ?1", params![root_id])?;
        } else {
            tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS scan_kept (id TEXT PRIMARY KEY); DELETE FROM scan_kept;")?;
            {
                let mut ins = tx.prepare("INSERT INTO scan_kept (id) VALUES (?1)")?;
                for id in &kept {
                    ins.execute(params![id])?;
                }
            }
            tx.execute(
                "DELETE FROM projects_fts WHERE id IN (SELECT id FROM projects WHERE root_id = ?1 AND id NOT IN (SELECT id FROM scan_kept))",
                params![root_id],
            )?;
            tx.execute(
                "DELETE FROM projects WHERE root_id = ?1 AND id NOT IN (SELECT id FROM scan_kept)",
                params![root_id],
            )?;
            tx.execute("DELETE FROM scan_kept", [])?;
        }
        let kept = kept.len() as u32;
        for p in projects {
            Self::insert_project(&tx, p)?;
        }
        tx.commit()?;
        Ok(kept)
    }

    /// Inserts or replaces a single project (after a watcher event or a metadata edit).
    pub fn upsert_project(&mut self, p: &Project) -> Result<()> {
        self.revision += 1;
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM projects_fts WHERE id = ?1", params![p.id])?;
        tx.execute("DELETE FROM projects WHERE id = ?1", params![p.id])?;
        Self::insert_project(&tx, p)?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove_project(&mut self, id: &str) -> Result<()> {
        self.revision += 1;
        self.conn.execute("DELETE FROM projects_fts WHERE id = ?1", params![id])?;
        self.conn.execute("DELETE FROM projects WHERE id = ?1", params![id])?;
        self.conn.execute("DELETE FROM thumbs WHERE project_id = ?1", params![id])?;
        self.conn.execute("DELETE FROM file_thumbs WHERE project_id = ?1", params![id])?;
        Ok(())
    }

    fn insert_project(tx: &rusqlite::Transaction, p: &Project) -> Result<()> {
        let (state, msg) = match &p.sidecar {
            SidecarState::Missing => ("missing", None),
            SidecarState::Ok => ("ok", None),
            SidecarState::Malformed(m) => ("malformed", Some(m.as_str())),
        };
        // An entry of a packed archive that cannot be decoded is a file of the project, but
        // no preview can come from it: the largest model being one would leave the project
        // without a picture while a readable model sits next to it (#118).
        let no_bytes = match p.packed.as_deref() {
            Some(archive) => crate::packed::noted_unreadable(archive, &p.warnings),
            None => Vec::new(),
        };
        let thumb = if no_bytes.is_empty() {
            thumbs::choose_source(&p.files, p.thumbnail.as_deref())
        } else {
            let readable: Vec<FileEntry> = p.files.iter().filter(|f| !no_bytes.contains(&f.rel_path)).cloned().collect();
            thumbs::choose_source(&readable, p.thumbnail.as_deref())
        };
        tx.execute(
            "INSERT INTO projects (id, root_id, rel_path, title, creator, license, source_url, description, material, supports_required, thumbnail, total_bytes, file_count, model_count, modified, added, sidecar_state, sidecar_message, warnings, offline, favorite, slicer, thumb_source, thumb_kind, packed)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25)",
            params![
                p.id,
                p.root_id,
                p.rel_path,
                p.title,
                p.creator,
                p.license,
                p.source_url,
                p.description,
                p.material,
                p.supports_required.map(|b| b as i32),
                p.thumbnail,
                p.total_bytes as i64,
                p.files.len() as i64,
                p.model_count as i64,
                ts(&p.modified),
                ts(&p.added),
                state,
                msg,
                serde_json::to_string(&p.warnings).unwrap_or_default(),
                p.offline as i32,
                p.favorite as i32,
                p.slicer,
                thumb.as_ref().map(|(rel, _)| rel.clone()),
                thumb.as_ref().map(|(_, k)| thumb_kind_str(*k)),
                p.packed,
            ],
        )?;
        let mut fs_stmt = tx.prepare_cached(
            "INSERT INTO files (project_id, rel_path, name, kind, size, modified, slicer, embedded_thumbnail, ext) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        )?;
        for f in &p.files {
            fs_stmt.execute(params![
                p.id,
                f.rel_path,
                f.name,
                kind_str(f.kind),
                f.size as i64,
                ts(&f.modified),
                f.slicer,
                f.embedded_thumbnail as i32,
                ext_of(&f.name)
            ])?;
        }
        let mut tag_stmt = tx.prepare_cached("INSERT OR IGNORE INTO tags (project_id, tag) VALUES (?1, ?2)")?;
        for t in &p.tags {
            tag_stmt.execute(params![p.id, t.to_lowercase()])?;
        }
        tx.execute(
            "INSERT INTO projects_fts (id, title, creator, description, tags, filenames) VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                p.id,
                p.title,
                p.creator,
                p.description,
                p.tags.join(" "),
                p.files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(" ")
            ],
        )?;
        Ok(())
    }

    pub fn mark_root_offline(&mut self, root_id: &str, offline: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE projects SET offline = ?2 WHERE root_id = ?1",
            params![root_id, offline as i32],
        )?;
        Ok(())
    }

    pub fn remove_root(&mut self, root_id: &str) -> Result<()> {
        self.revision += 1;
        self.conn
            .execute("DELETE FROM meta WHERE key = 'scanned:' || ?1", params![root_id])?;
        self.conn.execute(
            "DELETE FROM projects_fts WHERE id IN (SELECT id FROM projects WHERE root_id = ?1)",
            params![root_id],
        )?;
        self.conn.execute(
            "DELETE FROM thumbs WHERE project_id IN (SELECT id FROM projects WHERE root_id = ?1)",
            params![root_id],
        )?;
        self.conn.execute(
            "DELETE FROM file_thumbs WHERE project_id IN (SELECT id FROM projects WHERE root_id = ?1)",
            params![root_id],
        )?;
        self.conn.execute("DELETE FROM projects WHERE root_id = ?1", params![root_id])?;
        Ok(())
    }

    /// Takes the star off every project: for a start whose `collections.json`, where the
    /// favorites live, had to be set aside. The flag here is a copy of that file.
    pub fn clear_favorites(&mut self) -> Result<()> {
        self.conn.execute("UPDATE projects SET favorite = 0 WHERE favorite <> 0", [])?;
        Ok(())
    }

    pub fn set_favorite(&mut self, id: &str, favorite: bool) -> Result<bool> {
        let n = self
            .conn
            .execute("UPDATE projects SET favorite = ?2 WHERE id = ?1", params![id, favorite as i32])?;
        Ok(n > 0)
    }

    pub fn project(&self, id: &str) -> Result<Option<Project>> {
        let sql = format!(
            "SELECT p.id, p.root_id, p.rel_path, p.title, p.creator, p.license, p.source_url, p.description, p.material, p.supports_required, p.thumbnail, p.total_bytes, p.model_count, p.modified, p.sidecar_state, p.sidecar_message, p.warnings, p.offline, p.favorite, p.added, p.slicer, CASE WHEN {THUMB_VALID} THEN t.key END, p.packed FROM projects p{THUMB_JOIN} WHERE p.id = ?1"
        );
        let row = self
            .conn
            .query_row(&sql, params![id], |r| {
                let state: String = r.get(14)?;
                let msg: Option<String> = r.get(15)?;
                let warnings: String = r.get(16)?;
                Ok(Project {
                    id: r.get(0)?,
                    root_id: r.get(1)?,
                    rel_path: r.get(2)?,
                    title: r.get(3)?,
                    creator: r.get(4)?,
                    license: r.get(5)?,
                    source_url: r.get(6)?,
                    description: r.get(7)?,
                    tags: Vec::new(),
                    material: r.get(8)?,
                    supports_required: r.get::<_, Option<i32>>(9)?.map(|v| v != 0),
                    notes: None,
                    thumbnail: r.get(10)?,
                    files: Vec::new(),
                    total_bytes: r.get::<_, i64>(11)? as u64,
                    model_count: r.get::<_, i64>(12)? as u32,
                    modified: parse_ts(&r.get::<_, String>(13)?),
                    sidecar: match state.as_str() {
                        "ok" => SidecarState::Ok,
                        "malformed" => SidecarState::Malformed(msg.unwrap_or_default()),
                        _ => SidecarState::Missing,
                    },
                    sidecar_stamp: None,
                    warnings: serde_json::from_str(&warnings).unwrap_or_default(),
                    offline: r.get::<_, i32>(17)? != 0,
                    favorite: r.get::<_, i32>(18)? != 0,
                    added: parse_ts(&r.get::<_, String>(19)?),
                    slicer: r.get(20)?,
                    thumb: r.get(21)?,
                    packed: r.get(22)?,
                })
            })
            .optional()?;
        let Some(mut p) = row else { return Ok(None) };
        p.tags = self.tags_of(id)?;
        let mut st = self.conn.prepare_cached(
            "SELECT rel_path, name, kind, size, modified, slicer, embedded_thumbnail FROM files WHERE project_id = ?1 ORDER BY rel_path",
        )?;
        p.files = st
            .query_map(params![id], |r| {
                Ok(FileEntry {
                    rel_path: r.get(0)?,
                    name: r.get(1)?,
                    kind: kind_parse(&r.get::<_, String>(2)?),
                    size: r.get::<_, i64>(3)? as u64,
                    modified: parse_ts(&r.get::<_, String>(4)?),
                    slicer: r.get(5)?,
                    embedded_thumbnail: r.get::<_, i32>(6)? != 0,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Some(p))
    }

    /// The warnings the index holds for a project; none for one it does not know.
    pub fn warnings_of(&self, project_id: &str) -> Result<Vec<String>> {
        let raw: Option<String> = self
            .conn
            .query_row("SELECT warnings FROM projects WHERE id = ?1", params![project_id], |r| r.get(0))
            .optional()?;
        Ok(raw.and_then(|w| serde_json::from_str(&w).ok()).unwrap_or_default())
    }

    /// What the index remembers of a packed archive: the archive's own size and modified
    /// stamp as last seen, and the entries listed then. While both still match the file on
    /// disk the archive does not have to be opened again (LIB-9).
    pub fn packed_listing(&self, project_id: &str, archive_rel: &str) -> Result<Option<(u64, String, Vec<FileEntry>)>> {
        let seen: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT size, modified FROM files WHERE project_id = ?1 AND rel_path = ?2",
                params![project_id, archive_rel],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((size, modified)) = seen else { return Ok(None) };
        let prefix = format!("{archive_rel}/");
        let mut st = self.conn.prepare_cached(
            "SELECT rel_path, name, kind, size, modified, slicer, embedded_thumbnail FROM files WHERE project_id = ?1 AND substr(rel_path, 1, ?3) = ?2 ORDER BY rel_path",
        )?;
        let entries = st
            .query_map(params![project_id, prefix, prefix.chars().count() as i64], |r| {
                Ok(FileEntry {
                    rel_path: r.get(0)?,
                    name: r.get(1)?,
                    kind: kind_parse(&r.get::<_, String>(2)?),
                    size: r.get::<_, i64>(3)? as u64,
                    modified: parse_ts(&r.get::<_, String>(4)?),
                    slicer: r.get(5)?,
                    embedded_thumbnail: r.get::<_, i32>(6)? != 0,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Some((size as u64, modified, entries)))
    }

    /// The stamp format the index stores for file times (for comparing with `packed_listing`).
    pub fn stamp(t: &OffsetDateTime) -> String {
        ts(t)
    }

    fn tags_of(&self, id: &str) -> Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT tag FROM tags WHERE project_id = ?1 ORDER BY tag")?;
        let tags = st
            .query_map(params![id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(tags)
    }

    /// `collection`: member ids in collection order when the query is scoped to a collection.
    pub fn list(&self, q: &ListQuery, collection: Option<&[String]>) -> Result<Vec<ProjectSummary>> {
        let mut sql = format!("SELECT p.id, p.root_id, p.rel_path, p.title, p.creator, p.thumbnail, p.file_count, p.model_count, p.total_bytes, p.modified, p.sidecar_state, p.offline, p.favorite, p.added, p.slicer, CASE WHEN {THUMB_VALID} THEN t.key END, p.packed FROM projects p{THUMB_JOIN}");
        let mut where_: Vec<String> = Vec::new();
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(text) = q.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            // prefix match on every term, so typing feels instant
            let fts = text
                .split_whitespace()
                .map(|t| format!("\"{}\"*", t.replace('"', "")))
                .collect::<Vec<_>>()
                .join(" ");
            sql.push_str(" JOIN projects_fts f ON f.id = p.id");
            where_.push("projects_fts MATCH ?".into());
            args.push(Box::new(fts));
        }
        if let Some(root) = &q.root_id {
            where_.push("p.root_id = ?".into());
            args.push(Box::new(root.clone()));
        }
        if let Some(prefix) = q.path_prefix.as_deref().filter(|p| !p.is_empty()) {
            where_.push("(p.rel_path = ? OR p.rel_path LIKE ? ESCAPE '\\')".into());
            args.push(Box::new(prefix.to_string()));
            args.push(Box::new(format!(
                "{}/%",
                prefix.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
            )));
        }
        for tag in &q.tags {
            where_.push("EXISTS (SELECT 1 FROM tags t2 WHERE t2.project_id = p.id AND t2.tag = ?)".into());
            args.push(Box::new(tag.to_lowercase()));
        }
        if q.favorites {
            where_.push("p.favorite = 1".into());
        }
        if let Some(c) = q.creator.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            where_.push("p.creator = ? COLLATE NOCASE".into());
            args.push(Box::new(c.to_string()));
        }
        if let Some(l) = q.license.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            where_.push("p.license = ? COLLATE NOCASE".into());
            args.push(Box::new(l.to_string()));
        }
        if let Some(m) = q.material.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            where_.push("p.material = ? COLLATE NOCASE".into());
            args.push(Box::new(m.to_string()));
        }
        if let Some(e) = q
            .file_type
            .as_deref()
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty())
        {
            where_.push("EXISTS (SELECT 1 FROM files fx WHERE fx.project_id = p.id AND fx.kind = 'model' AND fx.ext = ?)".into());
            args.push(Box::new(e));
        }
        for m in &q.missing {
            where_.push(
                match m {
                    MissingField::Creator => "(p.creator IS NULL OR p.creator = '')",
                    MissingField::License => "(p.license IS NULL OR p.license = '')",
                    MissingField::Description => "(p.description IS NULL OR p.description = '')",
                    MissingField::SourceUrl => "(p.source_url IS NULL OR p.source_url = '')",
                    MissingField::Tags => "NOT EXISTS (SELECT 1 FROM tags tm WHERE tm.project_id = p.id)",
                }
                .into(),
            );
        }
        if let Some(ids) = &collection {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            where_.push(format!("p.id IN ({})", vec!["?"; ids.len()].join(",")));
            for id in ids.iter() {
                args.push(Box::new(id.clone()));
            }
        }
        if !where_.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&where_.join(" AND "));
        }
        sql.push_str(match q.sort {
            SortKey::Modified => " ORDER BY p.modified DESC, p.title COLLATE NOCASE",
            SortKey::Title => " ORDER BY p.title COLLATE NOCASE",
            SortKey::Creator => " ORDER BY p.creator IS NULL, p.creator COLLATE NOCASE, p.title COLLATE NOCASE",
            SortKey::Size => " ORDER BY p.total_bytes DESC",
            SortKey::Added => " ORDER BY p.added DESC, p.modified DESC, p.title COLLATE NOCASE",
            SortKey::Collection => " ORDER BY p.modified DESC, p.title COLLATE NOCASE",
        });
        if let Some(limit) = q.limit {
            sql.push_str(&format!(" LIMIT {} OFFSET {}", limit, q.offset.unwrap_or(0)));
        }
        let mut st = self.conn.prepare(&sql)?;
        let rows = st
            .query_map(rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())), |r| {
                Ok(ProjectSummary {
                    id: r.get(0)?,
                    root_id: r.get(1)?,
                    rel_path: r.get(2)?,
                    title: r.get(3)?,
                    creator: r.get(4)?,
                    tags: Vec::new(),
                    thumbnail: r.get(5)?,
                    file_count: r.get::<_, i64>(6)? as u32,
                    model_count: r.get::<_, i64>(7)? as u32,
                    total_bytes: r.get::<_, i64>(8)? as u64,
                    modified: parse_ts(&r.get::<_, String>(9)?),
                    has_sidecar: r.get::<_, String>(10)? == "ok",
                    offline: r.get::<_, i32>(11)? != 0,
                    favorite: r.get::<_, i32>(12)? != 0,
                    added: parse_ts(&r.get::<_, String>(13)?),
                    slicer: r.get(14)?,
                    thumb: r.get(15)?,
                    packed: r.get(16)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut out = rows;
        for p in &mut out {
            p.tags = self.tags_of(&p.id)?;
        }
        if q.sort == SortKey::Collection {
            if let Some(ids) = collection {
                out.sort_by_key(|p| ids.iter().position(|i| i == &p.id).unwrap_or(usize::MAX));
            }
        }
        Ok(out)
    }

    pub fn tag_counts(&self, root_id: Option<&str>) -> Result<Vec<TagCount>> {
        let mut st = self.conn.prepare(
            "SELECT t.tag, COUNT(*) FROM tags t JOIN projects p ON p.id = t.project_id WHERE (?1 IS NULL OR p.root_id = ?1) GROUP BY t.tag ORDER BY COUNT(*) DESC, t.tag",
        )?;
        let rows = st
            .query_map(params![root_id], |r| {
                Ok(TagCount {
                    tag: r.get(0)?,
                    count: r.get::<_, i64>(1)? as u32,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Attribute filter values with counts (NAV-5), most frequent first.
    pub fn facets(&self, root_id: Option<&str>) -> Result<Facets> {
        let column = |col: &str| -> Result<Vec<FacetCount>> {
            let mut st = self.conn.prepare(&format!(
                "SELECT p.{col}, COUNT(*) FROM projects p WHERE p.{col} IS NOT NULL AND p.{col} != '' AND (?1 IS NULL OR p.root_id = ?1) GROUP BY p.{col} COLLATE NOCASE ORDER BY COUNT(*) DESC, p.{col} COLLATE NOCASE"
            ))?;
            let rows = st
                .query_map(params![root_id], |r| {
                    Ok(FacetCount {
                        value: r.get(0)?,
                        count: r.get::<_, i64>(1)? as u32,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        };
        let mut st = self.conn.prepare(
            "SELECT f.ext, COUNT(DISTINCT f.project_id) FROM files f JOIN projects p ON p.id = f.project_id WHERE f.kind = 'model' AND f.ext != '' AND (?1 IS NULL OR p.root_id = ?1) GROUP BY f.ext ORDER BY COUNT(DISTINCT f.project_id) DESC, f.ext",
        )?;
        let file_types = st
            .query_map(params![root_id], |r| {
                Ok(FacetCount {
                    value: r.get(0)?,
                    count: r.get::<_, i64>(1)? as u32,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Facets {
            creators: column("creator")?,
            licenses: column("license")?,
            materials: column("material")?,
            file_types,
        })
    }

    pub fn count(&self, root_id: Option<&str>) -> Result<(u32, u64)> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(total_bytes),0) FROM projects WHERE (?1 IS NULL OR root_id = ?1)",
            params![root_id],
            |r| Ok((r.get::<_, i64>(0)? as u32, r.get::<_, i64>(1)? as u64)),
        )?)
    }

    pub fn favorite_count(&self) -> Result<u32> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM projects WHERE favorite = 1", [], |r| r.get::<_, i64>(0))? as u32)
    }

    /// Folder tree of one root, derived from project paths (every ancestor directory appears).
    pub fn folder_tree(&self, root_id: &str) -> Result<Vec<FolderNode>> {
        let mut st = self.conn.prepare("SELECT rel_path FROM projects WHERE root_id = ?1")?;
        let paths: Vec<String> = st
            .query_map(params![root_id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        #[derive(Default)]
        struct Node {
            count: u32,
            is_project: bool,
            children: BTreeMap<String, Node>,
        }
        let mut root = Node::default();
        for p in &paths {
            let mut cur = &mut root;
            cur.count += 1;
            if p.is_empty() {
                continue;
            }
            for seg in p.split('/') {
                cur = cur.children.entry(seg.to_string()).or_default();
                cur.count += 1;
            }
            cur.is_project = true;
        }
        fn build(prefix: &str, n: &Node) -> Vec<FolderNode> {
            n.children
                .iter()
                .map(|(name, child)| {
                    let rel = if prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{prefix}/{name}")
                    };
                    FolderNode {
                        name: name.clone(),
                        rel_path: rel.clone(),
                        project_count: child.count,
                        is_project: child.is_project,
                        children: build(&rel, child),
                    }
                })
                .collect()
        }
        Ok(build("", &root))
    }

    // ---- thumbnails -------------------------------------------------------------------

    /// Projects that need a thumbnail: online, with a source, and no current PNG or error
    /// for that exact source state. Newest first, so the visible top of the library fills in.
    pub fn thumb_queue(&self, limit: u32) -> Result<Vec<ThumbJob>> {
        let sql = format!(
            "SELECT p.id, p.thumb_source, p.thumb_kind, sf.size, sf.modified FROM projects p{THUMB_JOIN} WHERE p.offline = 0 AND p.thumb_source IS NOT NULL AND sf.rel_path IS NOT NULL AND NOT COALESCE({THUMB_VALID}, 0) ORDER BY p.added DESC, p.modified DESC LIMIT ?1"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st
            .query_map(params![limit], |r| {
                Ok(ThumbJob {
                    project_id: r.get(0)?,
                    rel_path: r.get(1)?,
                    source: thumb_kind_parse(&r.get::<_, String>(2)?),
                    size: r.get::<_, i64>(3)? as u64,
                    modified: r.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn thumb_stats(&self) -> Result<ThumbStats> {
        let sql = format!(
            "SELECT
               SUM(CASE WHEN {THUMB_VALID} AND t.key IS NOT NULL THEN 1 ELSE 0 END),
               SUM(CASE WHEN {THUMB_VALID} AND t.key IS NULL THEN 1 ELSE 0 END),
               SUM(CASE WHEN NOT COALESCE({THUMB_VALID}, 0) THEN 1 ELSE 0 END)
             FROM projects p{THUMB_JOIN} WHERE p.offline = 0 AND p.thumb_source IS NOT NULL AND sf.rel_path IS NOT NULL"
        );
        Ok(self.conn.query_row(&sql, [], |r| {
            Ok(ThumbStats {
                done: r.get::<_, Option<i64>>(0)?.unwrap_or(0) as u32,
                failed: r.get::<_, Option<i64>>(1)?.unwrap_or(0) as u32,
                pending: r.get::<_, Option<i64>>(2)?.unwrap_or(0) as u32,
            })
        })?)
    }

    /// Current source file state for a project's thumbnail, if it has a source.
    pub fn thumb_source(&self, project_id: &str) -> Result<Option<ThumbSourceState>> {
        Ok(self
            .conn
            .query_row(
                "SELECT p.thumb_source, p.thumb_kind, sf.size, sf.modified FROM projects p JOIN files sf ON sf.project_id = p.id AND sf.rel_path = p.thumb_source WHERE p.id = ?1",
                params![project_id],
                |r| {
                    Ok(ThumbSourceState {
                        rel_path: r.get(0)?,
                        source: thumb_kind_parse(&r.get::<_, String>(1)?),
                        size: r.get::<_, i64>(2)? as u64,
                        modified: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// Records a finished (key) or failed (error) thumbnail for the given source state.
    pub fn set_thumb(&mut self, project_id: &str, src: &ThumbSourceState, key: Option<&str>, error: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO thumbs (project_id, source_rel, source_size, source_mtime, key, error, updated) VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(project_id) DO UPDATE SET source_rel=excluded.source_rel, source_size=excluded.source_size, source_mtime=excluded.source_mtime, key=excluded.key, error=excluded.error, updated=excluded.updated",
            params![project_id, src.rel_path, src.size as i64, src.modified, key, error, ts(&OffsetDateTime::now_utc())],
        )?;
        Ok(())
    }

    /// The project a cached thumbnail belongs to (for `ThumbLocation::Project` lookups),
    /// whether it is the project's own preview or one of its files'.
    pub fn project_of_thumb(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT project_id FROM thumbs WHERE key = ?1 UNION ALL SELECT project_id FROM file_thumbs WHERE key = ?1 LIMIT 1",
                params![key],
                |r| r.get(0),
            )
            .optional()?)
    }

    // ---- previews of single model files (VIEW-8) ----------------------------------------

    /// What the index knows of one model file: size, modified stamp and whether it is a 3MF
    /// with a picture inside. `None` when the project has no such model file.
    pub fn model_file_state(&self, project_id: &str, rel: &str) -> Result<Option<FileState>> {
        Ok(self
            .conn
            .query_row(
                "SELECT size, modified, embedded_thumbnail FROM files WHERE project_id = ?1 AND rel_path = ?2 AND kind = 'model'",
                params![project_id, rel],
                |r| {
                    Ok(FileState {
                        size: r.get::<_, i64>(0)? as u64,
                        modified: r.get(1)?,
                        embedded: r.get::<_, i32>(2)? != 0,
                    })
                },
            )
            .optional()?)
    }

    /// The previews of a project's model files that are current (the file still has the size
    /// and time the preview or the failure was recorded for). The project's own preview
    /// stands in for the file it was rendered from, so that file is not rendered twice.
    pub fn file_thumbs(&self, project_id: &str) -> Result<Vec<FileThumb>> {
        let mut st = self.conn.prepare_cached(
            "SELECT f.rel_path, ft.key, ft.error FROM files f JOIN file_thumbs ft ON ft.project_id = f.project_id AND ft.rel_path = f.rel_path
             WHERE f.project_id = ?1 AND f.size = ft.source_size AND f.modified = ft.source_mtime ORDER BY f.rel_path",
        )?;
        let mut out = st
            .query_map(params![project_id], |r| {
                let key: Option<String> = r.get(1)?;
                let failed = key.is_none() && r.get::<_, Option<String>>(2)?.is_some();
                Ok(FileThumb {
                    rel_path: r.get(0)?,
                    key,
                    failed,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let own: Option<(String, String)> = self
            .conn
            .query_row(
                &format!(
                    "SELECT p.thumb_source, t.key FROM projects p{THUMB_JOIN} WHERE p.id = ?1 AND p.thumb_kind = 'render' AND t.key IS NOT NULL AND {THUMB_VALID}"
                ),
                params![project_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((rel, key)) = own {
            match out.iter_mut().find(|t| t.rel_path == rel) {
                Some(t) if t.key.is_none() => {
                    t.key = Some(key);
                    t.failed = false;
                }
                Some(_) => {}
                None => out.push(FileThumb {
                    rel_path: rel,
                    key: Some(key),
                    failed: false,
                }),
            }
            out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        }
        Ok(out)
    }

    /// Records a finished (key) or failed (error) preview of one model file.
    pub fn set_file_thumb(&mut self, project_id: &str, rel: &str, state: &FileState, key: Option<&str>, error: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO file_thumbs (project_id, rel_path, source_size, source_mtime, key, error, updated) VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(project_id, rel_path) DO UPDATE SET source_size=excluded.source_size, source_mtime=excluded.source_mtime, key=excluded.key, error=excluded.error, updated=excluded.updated",
            params![project_id, rel, state.size as i64, state.modified, key, error, ts(&OffsetDateTime::now_utc())],
        )?;
        Ok(())
    }

    /// The stored key of one file's preview, current or not.
    pub fn file_thumb_key(&self, project_id: &str, rel: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT key FROM file_thumbs WHERE project_id = ?1 AND rel_path = ?2 AND key IS NOT NULL",
                params![project_id, rel],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Forgets the previews of files the project no longer has (deleted, renamed, packed or
    /// unpacked) and returns the keys of their PNGs, for the engine to remove.
    pub fn prune_file_thumbs(&mut self, project_id: &str) -> Result<Vec<String>> {
        const GONE: &str = "project_id = ?1 AND rel_path NOT IN (SELECT rel_path FROM files WHERE project_id = ?1 AND kind = 'model')";
        let keys = self
            .conn
            .prepare_cached(&format!("SELECT key FROM file_thumbs WHERE {GONE} AND key IS NOT NULL"))?
            .query_map(params![project_id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        self.conn
            .execute(&format!("DELETE FROM file_thumbs WHERE {GONE}"), params![project_id])?;
        Ok(keys)
    }

    /// Forgets every file preview of one project and returns the keys of their PNGs.
    pub fn clear_file_thumbs(&mut self, project_id: &str) -> Result<Vec<String>> {
        let keys = self
            .conn
            .prepare_cached("SELECT key FROM file_thumbs WHERE project_id = ?1 AND key IS NOT NULL")?
            .query_map(params![project_id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        self.conn
            .execute("DELETE FROM file_thumbs WHERE project_id = ?1", params![project_id])?;
        Ok(keys)
    }

    pub fn rename_file_thumbs(&mut self, old_id: &str, new_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM file_thumbs WHERE project_id = ?1", params![new_id])?;
        self.conn.execute(
            "UPDATE file_thumbs SET project_id = ?2 WHERE project_id = ?1",
            params![old_id, new_id],
        )?;
        Ok(())
    }

    // ---- content hashes (duplicate detection, LIB-8) -----------------------------------

    /// Every model file of an online project: (project id, rel path, size, modified).
    pub fn model_files(&self) -> Result<Vec<(String, String, u64, String)>> {
        let mut st = self.conn.prepare(
            "SELECT f.project_id, f.rel_path, f.size, f.modified FROM files f JOIN projects p ON p.id = f.project_id WHERE f.kind = 'model' AND p.offline = 0",
        )?;
        let rows = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u64, r.get(3)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Cached hashes keyed by (project id, rel path): (size, modified, sha256). The cache is
    /// not tied to the projects table by a foreign key on purpose: a rescan rewrites project
    /// rows and would otherwise throw every hash away.
    pub fn file_hashes(&self) -> Result<HashCache> {
        let mut st = self
            .conn
            .prepare("SELECT project_id, rel_path, size, modified, sha256 FROM file_hashes")?;
        let rows = st.query_map([], |r| {
            Ok(((r.get(0)?, r.get(1)?), (r.get::<_, i64>(2)? as u64, r.get(3)?, r.get(4)?)))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            out.insert(k, v);
        }
        Ok(out)
    }

    pub fn set_file_hashes(&mut self, rows: &[(String, String, u64, String, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (pid, rel, size, modified, sha) in rows {
            tx.execute(
                "INSERT INTO file_hashes (project_id, rel_path, size, modified, sha256) VALUES (?1,?2,?3,?4,?5)
                 ON CONFLICT(project_id, rel_path) DO UPDATE SET size=excluded.size, modified=excluded.modified, sha256=excluded.sha256",
                params![pid, rel, *size as i64, modified, sha],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Drops hashes of files that are gone (project removed, file deleted or changed kind).
    pub fn prune_file_hashes(&mut self) -> Result<()> {
        self.conn.execute(
            "DELETE FROM file_hashes WHERE NOT EXISTS (SELECT 1 FROM files f WHERE f.project_id = file_hashes.project_id AND f.rel_path = file_hashes.rel_path)",
            [],
        )?;
        Ok(())
    }

    pub fn rename_file_hashes(&mut self, old_id: &str, new_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM file_hashes WHERE project_id = ?2", params![old_id, new_id])?;
        self.conn.execute(
            "UPDATE file_hashes SET project_id = ?2 WHERE project_id = ?1",
            params![old_id, new_id],
        )?;
        Ok(())
    }

    /// Every stored (project, key) pair, previews of projects and of single files alike, for
    /// cache maintenance.
    pub fn thumb_keys(&self) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare(
            "SELECT project_id, key FROM thumbs WHERE key IS NOT NULL UNION ALL SELECT project_id, key FROM file_thumbs WHERE key IS NOT NULL",
        )?;
        let rows = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The stored key of one project's thumbnail, if any.
    pub fn thumb_key(&self, project_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT key FROM thumbs WHERE project_id = ?1 AND key IS NOT NULL",
                params![project_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Forgets one project's thumbnail record (PNG or failure); it re-enters the queue.
    pub fn clear_thumb(&mut self, project_id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM thumbs WHERE project_id = ?1", params![project_id])?;
        Ok(())
    }

    pub fn rename_thumb(&mut self, old_id: &str, new_id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM thumbs WHERE project_id = ?1", params![new_id])?;
        self.conn
            .execute("UPDATE thumbs SET project_id = ?2 WHERE project_id = ?1", params![old_id, new_id])?;
        Ok(())
    }

    /// Forgets the thumbnail records of projects the index no longer has (removed outside the
    /// app, or with their root). Nothing else drops them, and the sweep of the cache at start
    /// keeps every PNG that still has a record (#124). Returns how many records went.
    pub fn prune_thumbs(&mut self) -> Result<usize> {
        const GONE: &str = "project_id NOT IN (SELECT id FROM projects)";
        let thumbs = self.conn.execute(&format!("DELETE FROM thumbs WHERE {GONE}"), [])?;
        let files = self.conn.execute(&format!("DELETE FROM file_thumbs WHERE {GONE}"), [])?;
        Ok(thumbs + files)
    }

    /// Clears every thumbnail record (the PNG files are removed by the engine).
    pub fn clear_thumbs(&mut self) -> Result<()> {
        self.conn.execute("DELETE FROM thumbs", [])?;
        self.conn.execute("DELETE FROM file_thumbs", [])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FileKind;

    fn proj(id: &str, rel: &str, title: &str, tags: &[&str], files: &[&str]) -> Project {
        Project {
            id: Project::make_id("r1", rel),
            root_id: "r1".into(),
            rel_path: rel.into(),
            title: title.into(),
            creator: Some(format!("creator of {id}")),
            license: None,
            source_url: None,
            description: Some("desc".into()),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            material: None,
            supports_required: None,
            notes: None,
            thumbnail: None,
            files: files
                .iter()
                .enumerate()
                .map(|(i, f)| FileEntry {
                    rel_path: f.to_string(),
                    name: f.to_string(),
                    kind: FileKind::from_extension(f.rsplit('.').next().unwrap()),
                    size: 10 + i as u64,
                    modified: OffsetDateTime::UNIX_EPOCH,
                    slicer: None,
                    embedded_thumbnail: false,
                })
                .collect(),
            total_bytes: 10 * files.len() as u64,
            model_count: files.iter().filter(|f| f.ends_with(".stl")).count() as u32,
            modified: OffsetDateTime::UNIX_EPOCH,
            sidecar: SidecarState::Missing,
            sidecar_stamp: None,
            warnings: vec![],
            offline: false,
            favorite: false,
            added: OffsetDateTime::UNIX_EPOCH,
            thumb: None,
            slicer: None,
            packed: None,
        }
    }

    #[test]
    fn rebuild_list_search_and_tree() {
        let mut ix = Index::open_in_memory().unwrap();
        ix.rebuild_root(
            "r1",
            &[
                proj(
                    "a",
                    "Gridfinity/Bins",
                    "Gridfinity Bins",
                    &["gridfinity", "organizer"],
                    &["bin_1x1.stl"],
                ),
                proj("b", "Gridfinity/Lids", "Lids", &["gridfinity"], &["lid.stl"]),
                proj("c", "Robotics/Arm", "Robotic Arm v4", &["robotics"], &["base.stl", "bom.pdf"]),
            ],
        )
        .unwrap();
        assert_eq!(ix.count(None).unwrap().0, 3);
        let all = ix.list(&ListQuery::default(), None).unwrap();
        assert_eq!(all.len(), 3);
        let grid = ix
            .list(
                &ListQuery {
                    tags: vec!["gridfinity".into()],
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(grid.len(), 2);
        let search = ix
            .list(
                &ListQuery {
                    text: Some("robo".into()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(search.len(), 1);
        assert_eq!(search[0].title, "Robotic Arm v4");
        let by_file = ix
            .list(
                &ListQuery {
                    text: Some("bom".into()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(by_file.len(), 1);
        let under = ix
            .list(
                &ListQuery {
                    path_prefix: Some("Gridfinity".into()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(under.len(), 2);
        let tree = ix.folder_tree("r1").unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].name, "Gridfinity");
        assert_eq!(tree[0].project_count, 2);
        assert_eq!(tree[0].children.len(), 2);
        // containers are folders, the leaves are the projects themselves
        assert!(!tree[0].is_project);
        assert!(tree[0].children.iter().all(|c| c.is_project));
        let tags = ix.tag_counts(None).unwrap();
        assert_eq!(tags[0].tag, "gridfinity");
        assert_eq!(tags[0].count, 2);
        let full = ix.project(&Project::make_id("r1", "Robotics/Arm")).unwrap().unwrap();
        assert_eq!(full.files.len(), 2);
        assert_eq!(full.tags, vec!["robotics"]);
        // favorites
        assert!(ix.set_favorite(&full.id, true).unwrap());
        let favs = ix
            .list(
                &ListQuery {
                    favorites: true,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        assert_eq!(favs.len(), 1);
        assert!(favs[0].favorite);
        assert_eq!(ix.favorite_count().unwrap(), 1);
        // rebuild replaces
        ix.rebuild_root("r1", &[proj("a", "Gridfinity/Bins", "Bins", &[], &["bin.stl"])])
            .unwrap();
        assert_eq!(ix.count(None).unwrap().0, 1);
        ix.mark_root_offline("r1", true).unwrap();
        assert!(ix.list(&ListQuery::default(), None).unwrap()[0].offline);
    }

    /// #115: a scan that could not read all of a root replaces what it saw and keeps the rest.
    #[test]
    fn rebuild_root_keeping_spares_the_rows_the_scan_could_not_see() {
        let dir = tempfile::tempdir().unwrap();
        let mut ix = Index::open(&dir.path().join("index.db")).unwrap();
        let p = |rel: &str, title: &str| proj(&format!("r1:{rel}"), rel, title, &[], &["m.stl"]);
        ix.rebuild_root(
            "r1",
            &[p("Open", "Open"), p("Locked/A", "A"), p("Locked/B", "B"), p("Gone", "Gone")],
        )
        .unwrap();
        let before = ix.revision();
        let kept = ix
            .rebuild_root_keeping("r1", &[p("Open", "Open, read again"), p("Locked/B", "B, read again")], |rel| {
                rel.starts_with("Locked/")
            })
            .unwrap();
        assert_eq!(kept, 1, "Locked/A; Locked/B was found and is replaced");
        assert!(ix.revision() > before);
        let mut titles: Vec<String> = ix.list(&ListQuery::default(), None).unwrap().into_iter().map(|s| s.title).collect();
        titles.sort();
        assert_eq!(titles, vec!["A", "B, read again", "Open, read again"]);
        assert_eq!(
            ix.project("r1:Locked/A").unwrap().unwrap().files.len(),
            1,
            "the kept row keeps its files"
        );
        assert_eq!(ix.warnings_of("r1:Locked/A").unwrap(), Vec::<String>::new());
        assert_eq!(ix.warnings_of("r1:nope").unwrap(), Vec::<String>::new());
        // the search table has one row per project again: the kept one, none of the removed
        let search = |ix: &Index, text: &str| {
            let q = ListQuery {
                text: Some(text.to_string()),
                ..Default::default()
            };
            ix.list(&q, None).unwrap().len()
        };
        assert_eq!(search(&ix, "Gone"), 0);
        assert_eq!(search(&ix, "again"), 2);
        let rows: i64 = ix.conn.query_row("SELECT COUNT(*) FROM projects_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 3);
        // the rows of another root are not touched by either way of deleting
        let mut elsewhere = proj("x", "X", "Elsewhere", &[], &["m.stl"]);
        elsewhere.id = Project::make_id("r2", "X");
        elsewhere.root_id = "r2".into();
        ix.rebuild_root("r2", &[elsewhere]).unwrap();
        ix.rebuild_root_keeping("r1", &[], |rel| rel == "Open").unwrap();
        assert_eq!(search(&ix, "Elsewhere"), 1);
        assert_eq!(search(&ix, "again"), 1, "Open was kept, Locked/B is gone");
        ix.rebuild_root("r1", &[]).unwrap();
        assert_eq!(search(&ix, "Elsewhere"), 1);
        let rows: i64 = ix.conn.query_row("SELECT COUNT(*) FROM projects_fts", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn thumbnail_queue_tracks_source_state() {
        let mut ix = Index::open_in_memory().unwrap();
        let a = proj("a", "A", "A", &[], &["small.stl", "big.stl"]);
        let b = proj("b", "B", "B", &[], &["notes.txt"]);
        ix.rebuild_root("r1", &[a.clone(), b]).unwrap();
        let q = ix.thumb_queue(10).unwrap();
        assert_eq!(q.len(), 1, "{q:?}");
        assert_eq!(q[0].rel_path, "big.stl");
        assert_eq!(q[0].source, ThumbSource::Render);
        assert_eq!(ix.thumb_stats().unwrap().pending, 1);

        let src = ix.thumb_source(&a.id).unwrap().unwrap();
        ix.set_thumb(&a.id, &src, Some("k.png"), None).unwrap();
        assert!(ix.thumb_queue(10).unwrap().is_empty());
        assert_eq!(
            ix.list(&ListQuery::default(), None)
                .unwrap()
                .iter()
                .find(|p| p.id == a.id)
                .unwrap()
                .thumb
                .as_deref(),
            Some("k.png")
        );
        assert_eq!(ix.thumb_stats().unwrap().done, 1);

        // the source file changes -> stale -> queued again, thumb hidden
        let mut a2 = a.clone();
        a2.files[1].size = 999;
        ix.upsert_project(&a2).unwrap();
        assert_eq!(ix.thumb_queue(10).unwrap().len(), 1);
        assert!(ix.project(&a.id).unwrap().unwrap().thumb.is_none());

        // a failure for the current state is not retried
        let src2 = ix.thumb_source(&a.id).unwrap().unwrap();
        ix.set_thumb(&a.id, &src2, None, Some("no webgl")).unwrap();
        assert!(ix.thumb_queue(10).unwrap().is_empty());
        assert_eq!(ix.thumb_stats().unwrap().failed, 1);

        // offline projects are not queued
        let mut a3 = a2.clone();
        a3.files[1].size = 1000;
        ix.upsert_project(&a3).unwrap();
        ix.mark_root_offline("r1", true).unwrap();
        assert!(ix.thumb_queue(10).unwrap().is_empty());

        // rename carries the record over
        ix.rename_thumb(&a.id, "r1:A2").unwrap();
        ix.remove_project(&a.id).unwrap();
    }

    #[test]
    fn collection_scope_keeps_manual_order() {
        let mut ix = Index::open_in_memory().unwrap();
        ix.rebuild_root(
            "r1",
            &[
                proj("a", "A", "A", &[], &["a.stl"]),
                proj("b", "B", "B", &[], &["b.stl"]),
                proj("c", "C", "C", &[], &["c.stl"]),
            ],
        )
        .unwrap();
        let ids = vec![Project::make_id("r1", "C"), Project::make_id("r1", "A"), "r1:gone".to_string()];
        let q = ListQuery {
            sort: SortKey::Collection,
            ..Default::default()
        };
        let out = ix.list(&q, Some(&ids)).unwrap();
        assert_eq!(out.iter().map(|p| p.rel_path.as_str()).collect::<Vec<_>>(), vec!["C", "A"]);
        let titled = ix
            .list(
                &ListQuery {
                    sort: SortKey::Title,
                    ..Default::default()
                },
                Some(&ids),
            )
            .unwrap();
        assert_eq!(titled.iter().map(|p| p.rel_path.as_str()).collect::<Vec<_>>(), vec!["A", "C"]);
        assert!(ix.list(&q, Some(&[])).unwrap().is_empty());
    }

    #[test]
    fn schema_bump_recreates_tables() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("index.sqlite");
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch("CREATE TABLE projects (id TEXT); INSERT INTO projects VALUES ('old'); PRAGMA user_version = 1;")
                .unwrap();
        }
        let ix = Index::open(&p).unwrap();
        assert_eq!(ix.count(None).unwrap().0, 0);
    }

    #[test]
    fn v4_keeps_rendered_previews_and_forgets_embedded_ones() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("index.sqlite");
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch(SCHEMA).unwrap();
            c.execute_batch("PRAGMA user_version = 4;").unwrap();
            for (id, kind) in [("r1:A", "render"), ("r1:B", "embedded")] {
                c.execute("INSERT INTO projects (id, root_id, rel_path, title, total_bytes, file_count, model_count, modified, added, sidecar_state, warnings, thumb_source, thumb_kind) VALUES (?1,'r1',?1,'t',10,1,1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','missing','[]','a.3mf',?2)", params![id, kind]).unwrap();
                c.execute("INSERT INTO thumbs (project_id, source_rel, source_size, source_mtime, key, updated) VALUES (?1,'a.3mf',10,'2026-01-01T00:00:00Z',?2,'2026-01-02T00:00:00Z')", params![id, format!("{kind}abcdefabcdefabcdef.png")]).unwrap();
            }
        }
        let ix = Index::open(&p).unwrap();
        let version: i64 = ix.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(
            ix.project_of_thumb("renderabcdefabcdefabcdef.png").unwrap().as_deref(),
            Some("r1:A")
        );
        assert_eq!(ix.project_of_thumb("embeddedabcdefabcdefabcdef.png").unwrap(), None);
        drop(ix);
        // opening again changes nothing: the step runs once
        let ix = Index::open(&p).unwrap();
        assert_eq!(
            ix.project_of_thumb("renderabcdefabcdefabcdef.png").unwrap().as_deref(),
            Some("r1:A")
        );
    }

    #[test]
    fn v2_migrates_in_place_keeping_thumbs() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("index.sqlite");
        {
            // a v2 database: same schema minus files.ext, with one project, its files and a thumb row
            let c = Connection::open(&p).unwrap();
            let v2 = SCHEMA
                .replace(", ext TEXT NOT NULL DEFAULT ''", "")
                .replace("CREATE INDEX IF NOT EXISTS files_ext ON files(ext);", "");
            c.execute_batch(&v2).unwrap();
            c.execute_batch("PRAGMA user_version = 2;").unwrap();
            c.execute("INSERT INTO projects (id, root_id, rel_path, title, total_bytes, file_count, model_count, modified, added, sidecar_state, warnings, thumb_source, thumb_kind) VALUES ('r1:A','r1','A','A',10,2,1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','missing','[]','a.STL','render')", []).unwrap();
            c.execute("INSERT INTO files (project_id, rel_path, name, kind, size, modified) VALUES ('r1:A','a.STL','a.STL','model',10,'2026-01-01T00:00:00Z'), ('r1:A','README','README','document',1,'2026-01-01T00:00:00Z')", []).unwrap();
            c.execute("INSERT INTO thumbs (project_id, source_rel, source_size, source_mtime, key, updated) VALUES ('r1:A','a.STL',10,'2026-01-01T00:00:00Z','abcdefabcdefabcdefabcdef.png','2026-01-02T00:00:00Z')", []).unwrap();
        }
        let ix = Index::open(&p).unwrap();
        let version: i64 = ix.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(
            ix.project_of_thumb("abcdefabcdefabcdefabcdef.png").unwrap().as_deref(),
            Some("r1:A")
        );
        let f = ix.facets(None).unwrap();
        assert_eq!(f.file_types.len(), 1);
        assert_eq!(f.file_types[0].value, "stl");
        assert_eq!(
            ix.list(
                &ListQuery {
                    file_type: Some("stl".into()),
                    ..Default::default()
                },
                None
            )
            .unwrap()
            .len(),
            1
        );
    }
    #[test]
    fn v4_gains_the_packed_column_in_place() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("index.sqlite");
        {
            // a v4 database: the schema before LIB-9, with a project and its thumbnail record
            let c = Connection::open(&p).unwrap();
            let v4 = SCHEMA.replace(
                "thumb_source TEXT, thumb_kind TEXT, packed TEXT",
                "thumb_source TEXT, thumb_kind TEXT",
            );
            assert!(!v4.contains("packed"));
            c.execute_batch(&v4).unwrap();
            c.execute_batch("PRAGMA user_version = 4;").unwrap();
            c.execute("INSERT INTO projects (id, root_id, rel_path, title, total_bytes, file_count, model_count, modified, added, sidecar_state, warnings, thumb_source, thumb_kind) VALUES ('r1:A','r1','A','A',10,1,1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','missing','[]','a.stl','render')", []).unwrap();
            c.execute("INSERT INTO files (project_id, rel_path, name, kind, size, modified, ext) VALUES ('r1:A','a.stl','a.stl','model',10,'2026-01-01T00:00:00Z','stl')", []).unwrap();
            c.execute("INSERT INTO thumbs (project_id, source_rel, source_size, source_mtime, key, updated) VALUES ('r1:A','a.stl',10,'2026-01-01T00:00:00Z','abcdefabcdefabcdefabcdef.png','2026-01-02T00:00:00Z')", []).unwrap();
        }
        let ix = Index::open(&p).unwrap();
        let version: i64 = ix.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let a = ix.project("r1:A").unwrap().unwrap();
        assert_eq!(a.packed, None);
        assert_eq!(
            a.thumb.as_deref(),
            Some("abcdefabcdefabcdefabcdef.png"),
            "the cached preview survives"
        );
        assert_eq!(ix.list(&ListQuery::default(), None).unwrap()[0].packed, None);
        // opening again is a no-op
        drop(ix);
        assert!(Index::open(&p).is_ok());
    }
    /// Version 5 existed in two shapes (see `init`); either one must come out as v6 with the
    /// packed column present and embedded previews forgotten, rendered ones kept.
    #[test]
    fn both_shapes_of_v5_end_up_the_same() {
        for with_packed_column in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let p = t.path().join("index.sqlite");
            {
                let c = Connection::open(&p).unwrap();
                let schema = if with_packed_column {
                    SCHEMA.to_string()
                } else {
                    SCHEMA.replace(
                        "thumb_source TEXT, thumb_kind TEXT, packed TEXT",
                        "thumb_source TEXT, thumb_kind TEXT",
                    )
                };
                c.execute_batch(&schema).unwrap();
                c.execute_batch("PRAGMA user_version = 5;").unwrap();
                for (id, kind) in [("r1:A", "render"), ("r1:B", "embedded")] {
                    c.execute("INSERT INTO projects (id, root_id, rel_path, title, total_bytes, file_count, model_count, modified, added, sidecar_state, warnings, thumb_source, thumb_kind) VALUES (?1,'r1',?1,'t',10,1,1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','missing','[]','a.3mf',?2)", params![id, kind]).unwrap();
                    c.execute("INSERT INTO thumbs (project_id, source_rel, source_size, source_mtime, key, updated) VALUES (?1,'a.3mf',10,'2026-01-01T00:00:00Z',?2,'2026-01-02T00:00:00Z')", params![id, format!("{kind}abcdefabcdefabcdef.png")]).unwrap();
                }
            }
            let ix = Index::open(&p).unwrap();
            let version: i64 = ix.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(version, SCHEMA_VERSION, "packed column before: {with_packed_column}");
            assert_eq!(
                ix.list(&ListQuery::default(), None).unwrap().len(),
                2,
                "the packed column can be read"
            );
            assert_eq!(ix.project("r1:A").unwrap().unwrap().packed, None);
            assert_eq!(
                ix.project_of_thumb("renderabcdefabcdefabcdef.png").unwrap().as_deref(),
                Some("r1:A")
            );
            assert_eq!(ix.project_of_thumb("embeddedabcdefabcdefabcdef.png").unwrap(), None);
        }
    }
}
