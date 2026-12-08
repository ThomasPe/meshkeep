//! How the engine writes and reads the small files it owns: `project.yaml`, `roots.json`,
//! `settings.json`, `collections.json`, `conventions.yaml`.

use crate::error::{io_err, EngineError, Result};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Replaces `path` with `bytes` so that a crash or a power loss leaves the old file or the
/// new one, never a part of it: written to `tmp` (same folder), flushed to the disk, then
/// renamed into place.
///
/// The flush is the point. A rename without it can outlive the data on a power loss, and the
/// file is then empty or cut short; for a `project.yaml` that is the user's metadata gone,
/// most likely on exFAT sticks and network shares (#135). The rename is flushed too, where
/// the system lets a folder be flushed (`sync_dir`): without that a file that was new can
/// be missing again after a power loss, although the save was reported as done.
///
/// A volume that cannot flush (some network shares answer "not supported", macOS for its
/// full flush on SMB) is written as before this function existed, without the guarantee: a
/// save that fails there every time would be worse than one that is as safe as the volume
/// allows.
pub(crate) fn write_atomic(path: &Path, tmp: &Path, bytes: &[u8]) -> Result<()> {
    let written = File::create(tmp).and_then(|mut f| {
        f.write_all(bytes)?;
        match f.sync_all() {
            Err(e) if flush_unsupported(&e) => {
                tracing::debug!("{}: this volume cannot flush ({e}); written without", tmp.display());
                Ok(())
            }
            other => other,
        }
    });
    if let Err(e) = written {
        let _ = fs::remove_file(tmp);
        return Err(EngineError::Io {
            path: tmp.to_path_buf(),
            source: e,
        });
    }
    if let Err(e) = fs::rename(tmp, path) {
        let _ = fs::remove_file(tmp);
        return Err(EngineError::Io {
            path: path.to_path_buf(),
            source: e,
        });
    }
    sync_dir(path);
    Ok(())
}

/// Whether a failed flush says "this volume has no such thing" and not "the data did not
/// reach the disk".
fn flush_unsupported(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{InvalidInput, Unsupported};
    // ENOTSUP on macOS is not mapped to `Unsupported` by every toolchain; ENOTTY is what a
    // file system answers that does not know the full-flush request at all
    matches!(e.kind(), Unsupported | InvalidInput) || (cfg!(target_vendor = "apple") && matches!(e.raw_os_error(), Some(25 | 45 | 102)))
}

/// Flushes the folder entry of `path` after a rename, as far as the system allows: on Unix
/// a folder can be opened and flushed, on Windows it cannot (the rename there is journaled
/// by NTFS; other volumes get what they give). Never an error: the file is in place, and
/// the caller's save has succeeded.
fn sync_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        if let Err(e) = File::open(dir).and_then(|d| d.sync_all()) {
            tracing::debug!("{}: folder not flushed ({e})", dir.display());
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// One of the app's own JSON stores, read at start.
pub(crate) struct Store<T> {
    pub value: T,
    /// The store did not parse: the file name its content was kept under, next to it.
    pub set_aside: Option<String>,
}

/// Reads a JSON store of the app's own, `T::default()` when there is none.
///
/// A file that does not parse (cut short by a crash, edited by hand into something else) is
/// moved aside as `<name>.broken-<unix seconds>` and the store starts from its defaults. It
/// used to be an error, which stopped the app from starting at all, with no way for the user
/// to get past it (#135). The copy is what they can repair or send; `set_aside` names it so
/// the window can say what happened.
pub(crate) fn read_store<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<Store<T>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Store {
                value: T::default(),
                set_aside: None,
            })
        }
        Err(e) => {
            return Err(EngineError::Io {
                path: path.to_path_buf(),
                source: e,
            })
        }
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(Store { value, set_aside: None }),
        Err(e) => {
            let aside = aside_path(path);
            fs::rename(path, &aside).map_err(io_err(path))?;
            let kept = aside.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            tracing::warn!("{name} cannot be read ({e}); kept as {kept}, starting from defaults");
            Ok(Store {
                value: T::default(),
                set_aside: Some(kept),
            })
        }
    }
}

/// A free name next to `path` for its broken content.
fn aside_path(path: &Path) -> PathBuf {
    let stamp = time::OffsetDateTime::now_utc().unix_timestamp();
    let named = |n: u32| {
        let mut name = path.as_os_str().to_owned();
        name.push(if n == 0 {
            format!(".broken-{stamp}")
        } else {
            format!(".broken-{stamp}-{n}")
        });
        PathBuf::from(name)
    };
    (0..).map(named).find(|p| !p.exists()).expect("a free name exists")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Thing {
        #[serde(default)]
        n: u32,
    }

    #[test]
    fn a_store_that_does_not_parse_is_set_aside_and_starts_empty() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("thing.json");
        // none yet
        let s = read_store::<Thing>(&path).unwrap();
        assert_eq!((s.value, s.set_aside), (Thing::default(), None));
        // a good one
        fs::write(&path, r#"{"n": 3}"#).unwrap();
        assert_eq!(read_store::<Thing>(&path).unwrap().value, Thing { n: 3 });
        // cut short, and one that is not text at all
        for broken in [&b"{\"n\": "[..], &[0xff, 0xfe, 0x00][..]] {
            fs::write(&path, broken).unwrap();
            let s = read_store::<Thing>(&path).unwrap();
            assert_eq!(s.value, Thing::default());
            let kept = s.set_aside.expect("the broken file is kept");
            assert!(kept.starts_with("thing.json.broken-"), "{kept}");
            assert_eq!(fs::read(t.path().join(&kept)).unwrap(), broken, "with its content");
            assert!(!path.exists(), "and is out of the way of the next save");
        }
    }

    #[test]
    fn an_atomic_write_replaces_the_file_and_leaves_no_temp_file() {
        let t = tempfile::tempdir().unwrap();
        let (path, tmp) = (t.path().join("a.json"), t.path().join("a.json.tmp"));
        write_atomic(&path, &tmp, b"one").unwrap();
        write_atomic(&path, &tmp, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert!(!tmp.exists());
        // a volume that has no flush is no failed write; a disk that is full is one
        assert!(flush_unsupported(&std::io::Error::from(std::io::ErrorKind::Unsupported)));
        assert!(!flush_unsupported(&std::io::Error::from(std::io::ErrorKind::StorageFull)));
        // a target that cannot be written leaves no temp file behind either
        let nowhere = t.path().join("missing").join("a.json");
        assert!(write_atomic(&nowhere, &t.path().join("b.tmp"), b"x").is_err());
        assert!(!t.path().join("b.tmp").exists());
    }
}
