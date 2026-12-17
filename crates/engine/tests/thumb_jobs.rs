//! Thumbnail bookkeeping (#124): a result belongs to the file state its job was handed out
//! for, and the records of projects that are gone do not keep their pictures alive.

use meshkeep_engine::model::{ListQuery, SyncMode};
use meshkeep_engine::Engine;
use std::fs;
use std::path::Path;

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
    0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63,
    0x60, 0x00, 0x02, 0x00, 0x00, 0x05, 0x00, 0x01, 0xE2, 0x26, 0x05, 0x9B, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42,
    0x60, 0x82,
];

fn touch(p: &Path, bytes: usize) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, vec![0u8; bytes]).unwrap();
}

fn id_of(engine: &Engine, title: &str) -> String {
    let list = engine.list_projects(&ListQuery::default()).unwrap();
    list.into_iter().find(|p| p.title == title).unwrap().id
}

#[test]
fn a_result_for_an_older_state_of_the_file_is_discarded() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Vase/vase.stl"), 100);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let vase = id_of(&engine, "Vase");

    // the job says which state of the file it is for
    let old = engine.thumb_queue(10).unwrap().remove(0);
    assert_eq!(
        (old.project_id.as_str(), old.rel_path.as_str(), old.size),
        (vase.as_str(), "vase.stl", 100)
    );
    assert!(!old.modified.is_empty());

    // The file is still being copied while the job runs: the render fails on half a file,
    // and a rescan has indexed the whole one before the failure comes back.
    touch(&lib.path().join("Vase/vase.stl"), 300);
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert!(!engine.thumbnail_failed_of(&old, "unexpected end of file").unwrap(), "not recorded");
    assert_eq!(engine.thumb_stats().unwrap().failed, 0, "or the finished file would never be tried");
    // a picture of the old model is not stored as the new file's either
    assert_eq!(engine.store_thumbnail_of(&old, TINY_PNG).unwrap(), None);
    assert!(engine.get_project(&vase).unwrap().thumb.is_none());

    // the project is still in the queue, with a job for what is there now
    let now = engine.thumb_queue(10).unwrap().remove(0);
    assert_eq!((now.project_id.as_str(), now.size), (vase.as_str(), 300));
    let key = engine
        .store_thumbnail_of(&now, TINY_PNG)
        .unwrap()
        .expect("the current state is stored");
    assert_eq!(engine.get_project(&vase).unwrap().thumb.as_deref(), Some(key.as_str()));
    assert!(engine.thumb_queue(10).unwrap().is_empty());

    // another file became the source: a job for the old one says nothing about it
    touch(&lib.path().join("Vase/bigger.stl"), 900);
    engine.scan_root(&root.id, |_| {}).unwrap();
    let next = engine.thumb_queue(10).unwrap().remove(0);
    assert_eq!(next.rel_path, "bigger.stl");
    assert!(!engine.thumbnail_failed_of(&now, "no webgl").unwrap());
    assert!(
        engine.thumbnail_failed_of(&next, "no webgl").unwrap(),
        "a failure for the current state counts"
    );
    assert_eq!(engine.thumb_stats().unwrap().failed, 1);
    assert!(
        engine.thumb_queue(10).unwrap().is_empty(),
        "and is not retried until the file changes"
    );

    // a job for a project that is gone has nothing to be stored for either
    fs::remove_dir_all(lib.path().join("Vase")).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(engine.store_thumbnail_of(&next, TINY_PNG).unwrap(), None);
}

#[test]
fn records_of_projects_that_are_gone_are_dropped_at_start_with_their_pictures() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Vase/vase.stl"), 100);
    touch(&lib.path().join("Bowl/bowl.stl"), 100);
    let (root, vase_key, bowl_key);
    {
        let mut engine = Engine::open(data.path()).unwrap();
        root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        vase_key = engine.store_thumbnail(&id_of(&engine, "Vase"), TINY_PNG).unwrap();
        bowl_key = engine.store_thumbnail(&id_of(&engine, "Bowl"), TINY_PNG).unwrap();
        // removed outside the app; the scan drops the project and leaves the record
        fs::remove_dir_all(lib.path().join("Bowl")).unwrap();
        engine.scan_root(&root.id, |_| {}).unwrap();
        assert!(engine.thumbnail_path(&bowl_key).unwrap().is_file(), "still there this session");
    }
    let engine = Engine::open(data.path()).unwrap();
    assert!(
        engine.thumbnail_path(&bowl_key).is_err(),
        "the picture of the removed project is gone"
    );
    assert!(engine.thumbnail_path(&vase_key).unwrap().is_file(), "the other one stays");
    assert_eq!(
        engine.get_project(&id_of(&engine, "Vase")).unwrap().thumb.as_deref(),
        Some(vase_key.as_str())
    );

    // A root that is offline keeps its projects (LIB-5), so it keeps their pictures too: a
    // drive that is unplugged for a week does not cost every thumbnail.
    drop(engine);
    let gone = lib.path().join("Vase");
    let parked = data.path().join("parked");
    fs::rename(lib.path(), &parked).unwrap();
    {
        let mut engine = Engine::open(data.path()).unwrap();
        assert!(engine.scan_root_as(&root.id, "startup", |_| {}).is_err());
    }
    let engine = Engine::open(data.path()).unwrap();
    assert!(engine.thumbnail_path(&vase_key).unwrap().is_file());
    assert!(!gone.exists());
}
