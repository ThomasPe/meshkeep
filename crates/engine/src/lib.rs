//! Meshkeep engine. Everything here is independent of the application shell (Tauri):
//! it only knows about directories, files and an SQLite file it may rebuild at any time.
//!
//! Rules this crate enforces (see docs/spec):
//! - The file system and `project.yaml` sidecars are the source of truth; the index is a cache.
//! - Scanning never writes to a library. Sidecars are created lazily, on the first edit.
//! - Sidecar writes are atomic (temp file, flushed, then renamed) and refuse to overwrite
//!   external changes.
//! - A missing root is reported as offline; its projects are never deleted from the index.

pub mod ai;
pub mod audit;
pub mod collections;
pub mod conventions;
pub mod diagnostics;
pub mod enrich;
pub mod error;
mod fsutil;
pub mod hash;
pub mod hints;
pub mod import;
pub mod index;
pub mod lock;
pub mod mcp;
pub mod model;
pub mod packed;
pub mod roots;
pub mod scan;
pub mod settings;
pub mod sidecar;
pub mod threemf;
pub mod thumbs;
pub mod watch;

mod engine;
pub use engine::{
    BatchFailure, BatchReport, BatchUpdate, CreatorSuggestion, CreatorSuggestions, Deleter, DuplicateGroup, DuplicateKind, DuplicateMember,
    DuplicateReport, Engine, HashProgress, ImportPlan, MoveFilesDest, MoveFilesReport, MoveReport, OrganizeReport, PackProgress,
    PackReport, PromoteFailure, PromoteItem, PromoteReport, ScanJob, ScanProgress, ScanWalk, SharedFile, StartupNotice, UpdateMetadata,
};
pub use error::{EngineError, Result};
pub use lock::SharedEngine;
