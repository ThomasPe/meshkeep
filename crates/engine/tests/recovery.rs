//! What the engine does when its own files are no good at start (#135): a store that does
//! not parse is set aside and the app starts from its defaults; a damaged index, which is a
//! cache, is made again. Neither stops the start.

use meshkeep_engine::model::{ListQuery, SyncMode};
use meshkeep_engine::{Engine, StartupNotice};
use std::fs;
use std::path::Path;

fn touch(p: &Path, bytes: usize) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, vec![0u8; bytes]).unwrap();
}

/// A library with one project in a manual root, a favorite and a changed setting, closed
/// again. Returns the data dir, the library and the project's id.
fn used_once() -> (tempfile::TempDir, tempfile::TempDir, String) {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Vase/vase.stl"), 100);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = engine.list_projects(&ListQuery::default()).unwrap()[0].id.clone();
    engine.set_favorite(&id, true).unwrap();
    engine.set_container_dirs(vec!["files".into(), "my-bundle".into()]).unwrap();
    assert!(engine.startup_notices().is_empty(), "a normal start has nothing to say");
    (data, lib, id)
}

/// The first half of the file: what a crash between write and flush can leave.
fn truncate(path: &Path) {
    let bytes = fs::read(path).unwrap();
    assert!(bytes.len() > 4, "{} has content", path.display());
    fs::write(path, &bytes[..bytes.len() / 2]).unwrap();
}

fn kept_copy(data: &Path, file: &str) -> Vec<String> {
    fs::read_dir(data)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&format!("{file}.broken-")))
        .collect()
}

fn reset_of<'a>(notices: &'a [StartupNotice], which: &str) -> Option<&'a str> {
    notices.iter().find_map(|n| match n {
        StartupNotice::StoreReset { file, kept } if file == which => Some(kept.as_str()),
        _ => None,
    })
}

#[test]
fn a_truncated_settings_file_starts_with_the_defaults_and_is_kept() {
    let (data, _lib, id) = used_once();
    let path = data.path().join("settings.json");
    truncate(&path);
    let broken = fs::read(&path).unwrap();

    let mut engine = Engine::open(data.path()).expect("the app starts");
    assert!(!engine.container_dirs().contains(&"my-bundle".to_string()), "defaults");
    let kept = reset_of(engine.startup_notices(), "settings.json")
        .expect("and says so")
        .to_string();
    assert_eq!(kept_copy(data.path(), "settings.json"), std::slice::from_ref(&kept));
    assert_eq!(fs::read(data.path().join(&kept)).unwrap(), broken, "the broken content is kept");
    // the rest is untouched: the root, its project, the favorite
    assert_eq!(engine.roots().unwrap().len(), 1);
    assert!(engine.get_project(&id).unwrap().favorite);
    assert_eq!(engine.startup_notices().len(), 1);

    // and the next save writes a good file again, which the start after it reads
    engine.set_container_dirs(vec!["other-bundle".into()]).unwrap();
    drop(engine);
    let engine = Engine::open(data.path()).unwrap();
    assert_eq!(engine.container_dirs(), ["other-bundle".to_string()]);
    assert!(engine.startup_notices().is_empty());
}

#[test]
fn a_truncated_collections_file_starts_empty_and_is_kept() {
    let (data, _lib, id) = used_once();
    truncate(&data.path().join("collections.json"));

    let mut engine = Engine::open(data.path()).expect("the app starts");
    let kept = reset_of(engine.startup_notices(), "collections.json").expect("and says so");
    assert_eq!(kept_copy(data.path(), "collections.json"), [kept]);
    let p = engine.get_project(&id).unwrap();
    assert!(!p.favorite, "favorites live in that file and start empty");
    assert_eq!(engine.roots().unwrap().len(), 1, "the folders are still there");
    engine.set_favorite(&id, true).unwrap();
    drop(engine);
    assert!(Engine::open(data.path()).unwrap().get_project(&id).unwrap().favorite);
}

#[test]
fn a_truncated_roots_file_starts_without_folders_and_is_kept() {
    let (data, lib, _id) = used_once();
    truncate(&data.path().join("roots.json"));

    let mut engine = Engine::open(data.path()).expect("the app starts");
    let kept = reset_of(engine.startup_notices(), "roots.json").expect("and says so");
    assert_eq!(kept_copy(data.path(), "roots.json"), [kept]);
    assert!(engine.roots().unwrap().is_empty());
    assert!(
        engine.list_projects(&ListQuery::default()).unwrap().is_empty(),
        "no projects of folders the app no longer knows"
    );
    // nothing in the library was touched, and adding the folder again brings it back
    assert!(lib.path().join("Vase/vase.stl").is_file());
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    assert_eq!(engine.scan_root(&root.id, |_| {}).unwrap().projects, 1);
}

#[test]
fn a_file_that_is_not_text_at_all_is_handled_the_same() {
    let (data, _lib, _id) = used_once();
    for file in ["settings.json", "roots.json", "collections.json"] {
        fs::write(data.path().join(file), [0xffu8, 0xfe, 0x00, 0x9f]).unwrap();
    }
    let engine = Engine::open(data.path()).expect("the app starts");
    for file in ["settings.json", "roots.json", "collections.json"] {
        assert!(reset_of(engine.startup_notices(), file).is_some(), "{file}");
    }
}

#[test]
fn a_garbage_index_is_made_again_and_every_root_is_read() {
    let (data, _lib, id) = used_once();
    let index = data.path().join("index.sqlite");
    for suffix in ["-wal", "-shm"] {
        let _ = fs::remove_file(data.path().join(format!("index.sqlite{suffix}")));
    }
    fs::write(&index, b"this is not a database, it only has the name of one").unwrap();

    let mut engine = Engine::open(data.path()).expect("the index is a cache: the app starts");
    assert_eq!(engine.startup_notices(), [StartupNotice::IndexRebuilt]);
    assert!(engine.list_projects(&ListQuery::default()).unwrap().is_empty(), "empty until read");
    // the root is a manual one, which a start otherwise leaves alone
    let roots = engine.roots().unwrap();
    assert_eq!(engine.roots_to_catch_up(), [roots[0].id.clone()]);
    engine.scan_root_as(&roots[0].id, "startup", |_| {}).unwrap();
    let p = engine.get_project(&id).expect("the same project, by the same id");
    assert!(p.favorite, "what is not in the index was never lost");

    // the start after that is an ordinary one
    drop(engine);
    let engine = Engine::open(data.path()).unwrap();
    assert!(engine.startup_notices().is_empty());
    assert!(engine.roots_to_catch_up().is_empty());
    assert_eq!(engine.list_projects(&ListQuery::default()).unwrap().len(), 1);
}

/// A schema statements fail on, as a migration that stopped half way used to leave it:
/// "duplicate column" on every start.
#[test]
fn an_index_with_a_half_done_schema_is_made_again() {
    let (data, _lib, _id) = used_once();
    let index = data.path().join("index.sqlite");
    {
        let conn = rusqlite::Connection::open(&index).unwrap();
        // the step from version 2 adds `files.ext`, which this file already has
        let has: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert!(has > 2, "the test knows the schema as of version 3 and later");
        conn.execute_batch("PRAGMA user_version = 2;").unwrap();
    }
    let engine = Engine::open(data.path()).expect("the app starts");
    assert_eq!(engine.startup_notices(), [StartupNotice::IndexRebuilt]);
    drop(engine);
    assert!(Engine::open(data.path()).unwrap().startup_notices().is_empty());
}
