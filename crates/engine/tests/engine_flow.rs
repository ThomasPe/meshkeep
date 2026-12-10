//! End-to-end engine flow on a temporary library: add root, scan, list, edit metadata
//! (lazy sidecar creation, conflict detection), offline handling.

use meshkeep_engine::model::{ListQuery, RootProblem, SidecarState, SyncMode};
use meshkeep_engine::{Engine, EngineError, PromoteItem, UpdateMetadata};
use std::fs;
use std::path::Path;

fn touch(p: &Path, bytes: usize) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, vec![0u8; bytes]).unwrap();
}

#[test]
fn add_scan_edit_conflict_offline() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Gridfinity/Bins/bin.stl"), 100);
    touch(&lib.path().join("Decor/Vase/vase.stl"), 200);
    touch(&lib.path().join("Decor/Vase/photo.jpg"), 50);

    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Watch).unwrap();
    assert!(matches!(
        engine.add_root(lib.path(), SyncMode::Watch),
        Err(EngineError::RootExists(_))
    ));

    let mut seen = 0;
    let report = engine.scan_root(&root.id, |p| seen = p.projects_found).unwrap();
    assert_eq!(report.projects, 2);
    assert_eq!(seen, 2);
    assert!(
        !lib.path().join("Gridfinity/Bins/project.yaml").exists(),
        "scan must not create sidecars"
    );

    let list = engine.list_projects(&ListQuery::default()).unwrap();
    assert_eq!(list.len(), 2);
    let vase = list.iter().find(|p| p.title == "Vase").unwrap();
    assert_eq!(vase.file_count, 2);

    // lazy sidecar creation on first edit
    let full = engine.get_project(&vase.id).unwrap();
    assert_eq!(full.sidecar, SidecarState::Missing);
    assert!(full.sidecar_stamp.is_none());
    let updated = engine
        .update_metadata(
            &vase.id,
            UpdateMetadata {
                tags: Some(vec!["Decor".into(), "vase".into(), " decor ".into()]),
                creator: Some("Lena".into()),
                expected_stamp: None,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated.tags, vec!["decor", "vase"]);
    assert_eq!(updated.sidecar, SidecarState::Ok);
    assert!(lib.path().join("Decor/Vase/project.yaml").exists());
    let stamp = updated.sidecar_stamp.unwrap();

    // index reflects the edit
    let by_tag = engine
        .list_projects(&ListQuery {
            tags: vec!["vase".into()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(by_tag.len(), 1);
    let by_text = engine
        .list_projects(&ListQuery {
            text: Some("lena".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(by_text.len(), 1);

    // external edit -> conflict, unless forced
    fs::write(
        lib.path().join("Decor/Vase/project.yaml"),
        "schema: 1\nmetadata:\n  title: Edited outside, longer text\n  tags: [external]\n",
    )
    .unwrap();
    let err = engine
        .update_metadata(
            &vase.id,
            UpdateMetadata {
                title: Some("Mine".into()),
                expected_stamp: Some(stamp),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, EngineError::SidecarConflict));
    let forced = engine
        .update_metadata(
            &vase.id,
            UpdateMetadata {
                title: Some("Mine".into()),
                force: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(forced.title, "Mine");
    assert_eq!(forced.tags, vec!["external"], "unrelated fields from the external edit survive");

    // offline root: projects stay, flagged offline; edits refused
    let moved = lib.path().with_extension("gone");
    fs::rename(lib.path(), &moved).unwrap();
    let roots = engine.roots().unwrap();
    assert_eq!(roots[0].status, meshkeep_engine::model::RootStatus::Offline);
    assert!(matches!(engine.scan_root(&root.id, |_| {}), Err(EngineError::RootOffline(_))));
    assert_eq!(engine.root(&root.id).unwrap().last_error_kind, Some(RootProblem::Unreachable));
    let still = engine.list_projects(&ListQuery::default()).unwrap();
    assert_eq!(still.len(), 2);
    assert!(still.iter().all(|p| p.offline));
    assert!(matches!(
        engine.update_metadata(&vase.id, UpdateMetadata::default()),
        Err(EngineError::RootOffline(_))
    ));
    fs::rename(&moved, lib.path()).unwrap();
    engine.roots().unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(engine.root(&root.id).unwrap().last_error_kind, None, "a good scan ends it");
    assert!(engine.list_projects(&ListQuery::default()).unwrap().iter().all(|p| !p.offline));

    // traversal guard
    assert!(engine.resolve_file(&vase.id, "../../etc/passwd").is_err());
    assert!(engine.resolve_file(&vase.id, "vase.stl").unwrap().ends_with("vase.stl"));
}

#[test]
fn favorites_rename_delete_and_thumbnails() {
    use meshkeep_engine::model::{SortKey, ThumbSource};
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Gridfinity/Bins/small.stl"), 100);
    touch(&lib.path().join("Gridfinity/Bins/big.stl"), 300);
    touch(&lib.path().join("Decor/Vase/vase.stl"), 200);
    touch(&lib.path().join("Decor/Vase/photo.jpg"), 50);
    touch(&lib.path().join("Docs/Only/readme.txt"), 5);
    touch(&lib.path().join("Docs/Only/thing.stl"), 7);

    let mut engine = Engine::open(data.path()).unwrap();
    engine.set_deleter(std::sync::Arc::new(|p: &Path| {
        if p.is_dir() {
            fs::remove_dir_all(p)
        } else {
            fs::remove_file(p)
        }
    }));
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let bins_id = format!("{}:Gridfinity/Bins", root.id);
    let vase_id = format!("{}:Decor/Vase", root.id);
    let only_id = format!("{}:Docs/Only", root.id);

    // favorites survive a rescan (they live in collections.json, not in the index)
    let fav = engine.set_favorite(&bins_id, true).unwrap();
    assert!(fav.favorite);
    engine.scan_root(&root.id, |_| {}).unwrap();
    let favs = engine
        .list_projects(&ListQuery {
            favorites: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(favs.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec![bins_id.as_str()]);
    assert_eq!(engine.favorite_count().unwrap(), 1);
    assert!(data.path().join("collections.json").exists());
    // sorting by "added" works and every project has a plausible added date
    let by_added = engine
        .list_projects(&ListQuery {
            sort: SortKey::Added,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(by_added.len(), 3);
    assert!(by_added.iter().all(|p| p.added.year() >= 2020));

    // thumbnails: queue picks the largest model per project, store + stale + failure
    let mut queue = engine.thumb_queue(10).unwrap();
    queue.sort_by(|a, b| a.project_id.cmp(&b.project_id));
    assert_eq!(queue.len(), 3, "{queue:?}");
    let bins_job = queue.iter().find(|j| j.project_id == bins_id).unwrap();
    assert_eq!((bins_job.rel_path.as_str(), bins_job.source), ("big.stl", ThumbSource::Render));
    let png = include_bytes!("../src/threemf.rs"); // not a PNG
    assert!(engine.store_thumbnail(&bins_id, png).is_err());
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63,
        0x60, 0x00, 0x02, 0x00, 0x00, 0x05, 0x00, 0x01, 0xE2, 0x26, 0x05, 0x9B, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42,
        0x60, 0x82,
    ];
    let key = engine.store_thumbnail(&bins_id, TINY_PNG).unwrap();
    assert!(engine.thumbnail_path(&key).unwrap().is_file());
    assert!(engine.thumbnail_path("../index.sqlite").is_err());
    assert_eq!(engine.get_project(&bins_id).unwrap().thumb.as_deref(), Some(key.as_str()));
    assert_eq!(engine.thumb_queue(10).unwrap().len(), 2);
    engine.thumbnail_failed(&vase_id, "no webgl").unwrap();
    assert_eq!(engine.thumb_queue(10).unwrap().len(), 1);
    let stats = engine.thumb_stats().unwrap();
    assert_eq!((stats.done, stats.failed, stats.pending), (1, 1, 1));
    // the source file grows -> stale -> queued again
    touch(&lib.path().join("Gridfinity/Bins/big.stl"), 301);
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert!(engine.get_project(&bins_id).unwrap().thumb.is_none());
    assert!(engine.thumb_queue(10).unwrap().iter().any(|j| j.project_id == bins_id));
    let key2 = engine.store_thumbnail(&bins_id, TINY_PNG).unwrap();
    assert_eq!(key, key2, "key is deterministic per project + source");
    // "re-render preview": the PNG goes, the project is queued again, a failure is forgotten too
    engine.reset_thumbnail(&bins_id).unwrap();
    assert!(engine.thumbnail_path(&key).is_err());
    assert!(engine.get_project(&bins_id).unwrap().thumb.is_none());
    assert!(engine.thumb_queue(10).unwrap().iter().any(|j| j.project_id == bins_id));
    engine.reset_thumbnail(&vase_id).unwrap();
    assert!(engine.thumb_queue(10).unwrap().iter().any(|j| j.project_id == vase_id));
    assert!(engine.reset_thumbnail("nope").is_err());
    engine.store_thumbnail(&bins_id, TINY_PNG).unwrap();

    // rename: collision check, favorites and thumbnail follow, old id is gone
    assert!(matches!(engine.rename_project(&bins_id, "Bins").unwrap().id.as_str(), id if id == bins_id));
    assert!(matches!(engine.rename_project(&bins_id, "Bi/ns"), Err(EngineError::InvalidName(_))));
    fs::create_dir_all(lib.path().join("Gridfinity/Taken")).unwrap();
    assert!(matches!(
        engine.rename_project(&bins_id, "Taken"),
        Err(EngineError::AlreadyExists(_))
    ));
    let renamed = engine.rename_project(&bins_id, "Bins v2").unwrap();
    assert_eq!(renamed.rel_path, "Gridfinity/Bins v2");
    assert!(renamed.favorite);
    assert_eq!(renamed.thumb.as_deref(), Some(key.as_str()));
    assert!(lib.path().join("Gridfinity/Bins v2/big.stl").exists());
    assert!(matches!(engine.get_project(&bins_id), Err(EngineError::ProjectNotFound(_))));
    assert_eq!(engine.favorite_count().unwrap(), 1);
    assert_eq!(engine.list_projects(&ListQuery::default()).unwrap().len(), 3);

    // move: into an existing container, into a new one, back to the root; collisions, the
    // project itself and the inbox are refused; favorites and thumbnails follow
    let bins_id = renamed.id.clone();
    let moved = engine
        .move_projects(std::slice::from_ref(&bins_id), &root.id, "Archive/2026")
        .unwrap();
    assert!(moved.failed.is_empty(), "{:?}", moved.failed);
    assert_eq!(moved.moved[0].rel_path, "Archive/2026/Bins v2");
    assert!(moved.moved[0].favorite);
    assert_eq!(moved.moved[0].thumb.as_deref(), Some(key.as_str()));
    assert!(lib.path().join("Archive/2026/Bins v2/big.stl").is_file());
    assert!(matches!(engine.get_project(&bins_id), Err(EngineError::ProjectNotFound(_))));
    let bins_id = moved.moved[0].id.clone();
    assert!(matches!(
        engine.move_projects(std::slice::from_ref(&bins_id), &root.id, "_Inbox"),
        Err(EngineError::NotAllowed(_))
    ));
    assert!(matches!(
        engine.move_projects(std::slice::from_ref(&bins_id), &root.id, "../x"),
        Err(EngineError::NotAllowed(_))
    ));
    // the destination may not be a project folder
    assert!(matches!(
        engine.move_projects(std::slice::from_ref(&bins_id), &root.id, "Decor/Vase"),
        Err(EngineError::NotAllowed(_))
    ));
    let same = engine
        .move_projects(std::slice::from_ref(&bins_id), &root.id, "Archive/2026")
        .unwrap();
    assert_eq!(same.moved[0].id, bins_id, "already there is a no-op");
    // into itself: the destination lies inside a project, refused before anything moves
    assert!(matches!(
        engine.move_projects(std::slice::from_ref(&bins_id), &root.id, "Archive/2026/Bins v2/sub"),
        Err(EngineError::NotAllowed(_))
    ));
    fs::create_dir_all(lib.path().join("Bins v2")).unwrap();
    let taken = engine.move_projects(&[bins_id.clone(), "nope".into()], &root.id, "").unwrap();
    assert_eq!(taken.failed.len(), 2);
    assert!(taken.failed[0].message.contains("exists"), "{}", taken.failed[0].message);
    fs::remove_dir(lib.path().join("Bins v2")).unwrap();
    let back = engine.move_projects(std::slice::from_ref(&bins_id), &root.id, "").unwrap();
    assert_eq!(back.moved[0].rel_path, "Bins v2");
    assert_eq!(engine.favorite_count().unwrap(), 1);
    assert_eq!(engine.list_projects(&ListQuery::default()).unwrap().len(), 3);
    let renamed = back.moved[0].clone();
    let bins_id = renamed.id.clone();
    let _ = &bins_id;

    // delete a file: project stays while it still has a model, disappears otherwise
    assert!(matches!(
        engine.delete_file(&vase_id, "project.yaml"),
        Err(EngineError::NotAllowed(_))
    ));
    let after = engine.delete_file(&vase_id, "photo.jpg").unwrap().unwrap();
    assert_eq!(after.files.len(), 1);
    assert!(!lib.path().join("Decor/Vase/photo.jpg").exists());
    assert!(engine.delete_file(&only_id, "thing.stl").unwrap().is_none());
    assert!(matches!(engine.get_project(&only_id), Err(EngineError::ProjectNotFound(_))));
    assert!(lib.path().join("Docs/Only/readme.txt").exists(), "other files stay");

    // delete a project
    engine.delete_project(&renamed.id).unwrap();
    assert!(!lib.path().join("Gridfinity/Bins v2").exists());
    assert_eq!(engine.favorite_count().unwrap(), 0);
    assert_eq!(engine.list_projects(&ListQuery::default()).unwrap().len(), 1);
    let root_project = engine.list_projects(&ListQuery::default()).unwrap();
    assert_eq!(root_project[0].id, vase_id);

    // poll due-check
    let polled = engine.set_root_mode(&root.id, SyncMode::Poll, Some(60)).unwrap();
    assert_eq!(polled.poll_interval_secs, 60);
    let now = time::OffsetDateTime::now_utc();
    assert!(engine.poll_due(now).is_empty(), "scanned moments ago");
    assert_eq!(engine.poll_due(now + time::Duration::seconds(61)), vec![root.id.clone()]);

    // clearing the cache
    engine.clear_thumbnails().unwrap();
    assert!(!data.path().join("thumbs").exists());
}

#[test]
fn import_inbox_and_collections_through_the_engine() {
    use meshkeep_engine::import::{ArchivePolicy, ImportRequest, ImportRequestItem};
    use meshkeep_engine::model::SortKey;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let drop = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Existing/part.stl"), 10);
    touch(&drop.path().join("Dropped Folder/a.stl"), 10);
    touch(&drop.path().join("loose.stl"), 10);

    let mut engine = Engine::open(data.path()).unwrap();
    engine.set_deleter(std::sync::Arc::new(|p: &Path| {
        if p.is_dir() {
            fs::remove_dir_all(p)
        } else {
            fs::remove_file(p)
        }
    }));
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();

    let items = engine.analyze_import(&[drop.path().join("Dropped Folder"), drop.path().join("loose.stl")]);
    assert_eq!(items.len(), 2);
    let report = engine
        .execute_import(
            &ImportRequest {
                root_id: root.id.clone(),
                archive_policy: ArchivePolicy::Keep,
                apply_hints: false,
                fetch_pages: false,
                items: items
                    .iter()
                    .map(|i| ImportRequestItem {
                        source: i.source.clone(),
                        action: i.action,
                        name: i.name.clone(),
                    })
                    .collect(),
            },
            |_| {},
        )
        .unwrap();
    assert_eq!(report.projects, vec!["Dropped Folder"]);
    assert_eq!(report.inbox_files, 1);
    // the root was rescanned: the new project is listed, the inbox is not a project
    let list = engine.list_projects(&ListQuery::default()).unwrap();
    let mut names: Vec<_> = list.iter().map(|p| p.rel_path.as_str()).collect();
    names.sort();
    assert_eq!(names, vec!["Dropped Folder", "Existing"]);
    assert_eq!(engine.list_inbox(&root.id).unwrap().len(), 1);
    // batch promote: each file its own project; a missing file or taken name fails alone
    fs::write(lib.path().join("_Inbox/second.stl"), b"solid s\nendsolid s\n").unwrap();
    let report = engine
        .promote_inbox_each(
            &root.id,
            &[
                PromoteItem {
                    file: "loose.stl".into(),
                    name: "From Inbox".into(),
                },
                PromoteItem {
                    file: "second.stl".into(),
                    name: "Existing".into(),
                },
                PromoteItem {
                    file: "gone.stl".into(),
                    name: "Gone".into(),
                },
            ],
        )
        .unwrap();
    assert_eq!(report.created.len(), 1);
    assert_eq!(report.created[0].rel_path, "From Inbox");
    assert_eq!(report.created[0].model_count, 1);
    let failed: Vec<_> = report.failed.iter().map(|f| f.file.as_str()).collect();
    assert_eq!(failed, vec!["second.stl", "gone.stl"]);
    assert_eq!(engine.list_inbox(&root.id).unwrap().len(), 1, "second.stl stays in the inbox");
    let promoted = report.created[0].clone();
    let second = engine.promote_inbox(&root.id, &["second.stl".into()], "Second").unwrap();
    assert_eq!(second.rel_path, "Second");
    assert!(engine.list_inbox(&root.id).unwrap().is_empty());
    assert_eq!(engine.list_projects(&ListQuery::default()).unwrap().len(), 4);

    // collections: membership, manual order, rename and delete keep references straight
    let c = engine.create_collection("Desk").unwrap();
    let existing = format!("{}:Existing", root.id);
    engine.add_to_collection(&c.id, &[promoted.id.clone(), existing.clone()]).unwrap();
    let q = ListQuery {
        collection_id: Some(c.id.clone()),
        sort: SortKey::Collection,
        ..Default::default()
    };
    let members = engine.list_projects(&q).unwrap();
    assert_eq!(
        members.iter().map(|p| p.rel_path.as_str()).collect::<Vec<_>>(),
        vec!["From Inbox", "Existing"]
    );
    engine.reorder_collection(&c.id, &[existing.clone(), promoted.id.clone()]).unwrap();
    assert_eq!(engine.list_projects(&q).unwrap()[0].rel_path, "Existing");
    let renamed = engine.rename_project(&promoted.id, "Inbox Thing").unwrap();
    assert!(engine.collections()[0].projects.contains(&renamed.id));
    engine.delete_project(&renamed.id).unwrap();
    assert_eq!(engine.collections()[0].projects, vec![existing.clone()]);
    let smart = engine
        .create_smart_collection(
            "Everything",
            ListQuery {
                text: Some("exist".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(engine.list_smart_collection(&smart.id, None).unwrap().len(), 1);
    assert!(matches!(
        engine.list_projects(&ListQuery {
            collection_id: Some("nope".into()),
            ..Default::default()
        }),
        Err(EngineError::ProjectNotFound(_))
    ));
}

#[test]
fn scan_status_and_creator_filter() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("A/a.stl"), 10);
    touch(&lib.path().join("B/b.stl"), 10);
    fs::write(lib.path().join("B/project.yaml"), "metadata:\n  creator: Lena Hofer\n").unwrap();
    fs::write(lib.path().join("A/project.yaml"), "metadata: [broken").unwrap();
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root_as(&root.id, "startup", |_| {}).unwrap();
    let r = engine.root(&root.id).unwrap();
    let s = r.last_scan.expect("summary recorded");
    assert_eq!((s.projects, s.files, s.trigger.as_str()), (2, 2, "startup"));
    assert_eq!(s.warning_count, 1, "{:?}", s.warnings);
    assert!(r.last_error.is_none());
    engine.set_root_error(&root.id, "cannot watch").unwrap();
    assert_eq!(engine.root(&root.id).unwrap().last_error.as_deref(), Some("cannot watch"));
    assert_eq!(
        engine.root(&root.id).unwrap().last_error_kind,
        None,
        "a message without a kind of its own"
    );
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert!(engine.root(&root.id).unwrap().last_error.is_none(), "a good scan clears the error");

    // "cannot be watched" is the exception: the catch-up scan after a failed watcher start
    // must not erase the only lasting sign that nothing watches the folder
    let note = |engine: &Engine| engine.root(&root.id).unwrap().last_error;
    engine.set_watch_error(&root.id, Some("cannot watch for changes")).unwrap();
    engine.scan_root_as(&root.id, "catchup", |_| {}).unwrap();
    assert_eq!(
        note(&engine).as_deref(),
        Some("cannot watch for changes"),
        "kept through a good scan"
    );
    // #154: the window words this one itself, so it comes with its kind, through the scan too
    let kind = |engine: &Engine| engine.root(&root.id).unwrap().last_error_kind;
    assert_eq!(kind(&engine), Some(RootProblem::NotWatched));
    // a watcher that starts takes it back
    engine.set_watch_error(&root.id, None).unwrap();
    assert_eq!((note(&engine), kind(&engine)), (None, None));
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(note(&engine), None, "and it does not come back");
    // so does a change of the mode: the note belonged to the watcher of the old one
    engine.set_watch_error(&root.id, Some("cannot watch for changes")).unwrap();
    // (a call that leaves the mode as it is changes no watcher, so the note stays)
    let mode = engine.root(&root.id).unwrap().mode;
    engine.set_root_mode(&root.id, mode, Some(120)).unwrap();
    assert_eq!(note(&engine).as_deref(), Some("cannot watch for changes"));
    assert_eq!(engine.root(&root.id).unwrap().poll_interval_secs, 120);
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(
        note(&engine).as_deref(),
        Some("cannot watch for changes"),
        "still kept through scans"
    );
    engine.set_root_mode(&root.id, SyncMode::Poll, None).unwrap();
    assert_eq!(note(&engine), None);
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(note(&engine), None);
    // taking the note back leaves another problem recorded since alone
    engine.set_root_mode(&root.id, SyncMode::Manual, None).unwrap();
    engine.set_watch_error(&root.id, Some("cannot watch for changes")).unwrap();
    engine.set_root_error(&root.id, "something else").unwrap();
    engine.set_watch_error(&root.id, None).unwrap();
    assert_eq!(note(&engine).as_deref(), Some("something else"));
    assert_eq!(kind(&engine), None, "the kind went with the message it belonged to");
    engine.scan_root(&root.id, |_| {}).unwrap();
    let by_creator = engine
        .list_projects(&ListQuery {
            creator: Some("lena hofer".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(by_creator.len(), 1);
    assert_eq!(by_creator[0].rel_path, "B");
    // persisted across reopen
    drop(engine);
    let engine = Engine::open(data.path()).unwrap();
    assert!(engine.root(&root.id).unwrap().last_scan.is_some());
}

// ---- D5: persisted settings, facets, batch edits, project-side thumbnails ----------------
#[test]
fn settings_facets_batch_and_project_thumbnails() {
    use meshkeep_engine::model::ThumbLocation;
    use meshkeep_engine::BatchUpdate;
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63,
        0x60, 0x00, 0x02, 0x00, 0x00, 0x05, 0x00, 0x01, 0xE2, 0x26, 0x05, 0x9B, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42,
        0x60, 0x82,
    ];
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("A/a.stl"), 10);
    touch(&lib.path().join("B/b.3mf"), 10);
    touch(&lib.path().join("B/b.STL"), 12);
    touch(&lib.path().join("C/c.obj"), 10);
    fs::write(
        lib.path().join("A/project.yaml"),
        "metadata:\n  creator: Lena\n  license: CC-BY-4.0\n  tags: [decor]\nprinting:\n  recommended_material: PLA\n",
    )
    .unwrap();
    fs::write(
        lib.path().join("B/project.yaml"),
        "metadata:\n  creator: Lena\n  license: cc-by-4.0\nprinting:\n  recommended_material: PETG\n",
    )
    .unwrap();

    // settings persist across reopen (ignore patterns were lost on restart before D5)
    {
        let mut engine = Engine::open(data.path()).unwrap();
        assert_eq!(engine.thumb_location(), ThumbLocation::AppData);
        let mut ignore = engine.ignore_patterns().to_vec();
        ignore.push("*.bak".into());
        engine.set_ignore_patterns(ignore).unwrap();
        engine.set_container_dirs(vec!["files".into(), " ".into()]).unwrap();
        engine.set_thumb_location(ThumbLocation::Project).unwrap();
        assert!(
            engine.set_ignore_patterns(vec!["[".into()]).is_err(),
            "invalid pattern is rejected and not stored"
        );
    }
    let mut engine = Engine::open(data.path()).unwrap();
    assert!(engine.ignore_patterns().iter().any(|p| p == "*.bak"));
    assert_eq!(engine.container_dirs(), ["files"]);
    assert_eq!(engine.thumb_location(), ThumbLocation::Project);
    assert!(data.path().join("settings.json").is_file());

    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();

    // facets and the matching filters
    let f = engine.facets(None).unwrap();
    assert_eq!(f.creators.len(), 1);
    assert_eq!((f.creators[0].value.as_str(), f.creators[0].count), ("Lena", 2));
    assert_eq!(f.licenses.len(), 1, "licenses group case-insensitively: {:?}", f.licenses);
    assert_eq!(f.licenses[0].count, 2);
    assert_eq!(
        f.materials.iter().map(|m| (m.value.as_str(), m.count)).collect::<Vec<_>>(),
        vec![("PETG", 1), ("PLA", 1)]
    );
    assert_eq!(
        f.file_types.iter().map(|m| (m.value.as_str(), m.count)).collect::<Vec<_>>(),
        vec![("stl", 2), ("3mf", 1), ("obj", 1)]
    );
    let q = |license: Option<&str>, material: Option<&str>, file_type: Option<&str>| ListQuery {
        license: license.map(String::from),
        material: material.map(String::from),
        file_type: file_type.map(String::from),
        ..Default::default()
    };
    assert_eq!(engine.list_projects(&q(Some("CC-BY-4.0"), None, None)).unwrap().len(), 2);
    assert_eq!(engine.list_projects(&q(None, Some("petg"), None)).unwrap().len(), 1);
    assert_eq!(engine.list_projects(&q(None, None, Some(".STL"))).unwrap().len(), 2);
    assert_eq!(
        engine.list_projects(&q(Some("CC-BY-4.0"), Some("PLA"), Some("obj"))).unwrap().len(),
        0
    );
    let root_scoped = engine.facets(Some("nope")).unwrap();
    assert!(root_scoped.creators.is_empty());

    // batch update: tags merged, creator set, one failing id reported, others still written
    let ids: Vec<String> = engine
        .list_projects(&ListQuery::default())
        .unwrap()
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(ids.len(), 3);
    let mut with_bad = ids.clone();
    with_bad.push("r0:missing".into());
    let report = engine
        .batch_update_metadata(
            &with_bad,
            &BatchUpdate {
                add_tags: vec!["Batch".into(), " shared ".into()],
                remove_tags: vec!["decor".into()],
                creator: Some("Studio".into()),
                license: None,
            },
        )
        .unwrap();
    assert_eq!(report.updated, 3);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].project_id, "r0:missing");
    for id in &ids {
        let p = engine.get_project(id).unwrap();
        assert_eq!(p.creator.as_deref(), Some("Studio"));
        assert!(
            p.tags.contains(&"batch".to_string()) && p.tags.contains(&"shared".to_string()),
            "{:?}",
            p.tags
        );
        assert!(!p.tags.contains(&"decor".to_string()));
    }
    assert!(
        lib.path().join("C/project.yaml").is_file(),
        "lazily created for the sidecar-less project"
    );
    let a_id = ids.iter().find(|i| i.ends_with(":A")).unwrap().clone();
    assert_eq!(
        engine.get_project(&a_id).unwrap().license.as_deref(),
        Some("CC-BY-4.0"),
        "untouched field keeps its value"
    );
    assert_eq!(engine.facets(None).unwrap().creators[0].value, "Studio");

    // project-side thumbnails: written under <project>/.cache/thumbs, served by key, never indexed
    let c_id = ids.iter().find(|i| i.ends_with(":C")).unwrap().clone();
    let key = engine.store_thumbnail(&c_id, TINY_PNG).unwrap();
    let in_project = lib.path().join("C/.cache/thumbs").join(&key);
    assert!(in_project.is_file(), "{}", in_project.display());
    assert!(!data.path().join("thumbs").join(&key).exists());
    assert_eq!(engine.thumbnail_path(&key).unwrap(), in_project);
    engine.scan_root(&root.id, |_| {}).unwrap();
    let c = engine.get_project(&c_id).unwrap();
    assert!(c.files.iter().all(|f| !f.rel_path.starts_with(".cache")), "{:?}", c.files);
    assert_eq!(c.thumb.as_deref(), Some(key.as_str()), "survives a rescan");
    // back to app data: new renders go there, the old file is still found until cleared
    engine.set_thumb_location(ThumbLocation::AppData).unwrap();
    let a_key = engine.store_thumbnail(&a_id, TINY_PNG).unwrap();
    assert!(data.path().join("thumbs").join(&a_key).is_file());
    assert!(engine.thumbnail_path(&key).is_ok());
    engine.clear_thumbnails().unwrap();
    assert!(!in_project.exists());
    assert!(!lib.path().join("C/.cache").exists(), "empty cache folders are removed too");
    assert!(engine.thumbnail_path(&key).is_err());
    assert_eq!(engine.thumb_stats().unwrap().done, 0);
}

#[test]
fn duplicate_detection_by_content() {
    use meshkeep_engine::DuplicateKind;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let write = |p: &str, bytes: &[u8]| {
        let path = lib.path().join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    };
    // A and B: identical model sets (same bytes, different names); C shares one file with A
    // but has another; D has a file of the same size as A's but different content; E is unique
    write("Dragons/A/dragon.stl", b"solid dragon 1");
    write("Dragons/A/wings.stl", b"solid wings 1");
    write("Copies/B/dragon_copy.stl", b"solid dragon 1");
    write("Copies/B/wings_copy.stl", b"solid wings 1");
    write("Copies/B/photo.jpg", b"not a model");
    write("Mixed/C/dragon.stl", b"solid dragon 1");
    write("Mixed/C/base.stl", b"solid base 11");
    write("Other/D/same_size.stl", b"solid dragon 2");
    write("Other/E/unique.stl", b"solid unique model");
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();

    let mut seen = Vec::new();
    let report = engine.find_duplicates(|p| seen.push(p)).unwrap();
    // dragon x3 + same_size (14 bytes), wings x2 + base (13 bytes): base shares a size only
    assert_eq!(report.candidates, 7);
    assert_eq!(report.hashed, 7);
    assert!(seen.last().is_some_and(|p| p.done == p.total));
    assert_eq!(report.groups.len(), 1, "{:?}", report.groups);
    let g = &report.groups[0];
    assert_eq!(g.kind, DuplicateKind::Overlap, "C makes the component an overlap");
    assert_eq!(g.files, 2);
    let names: Vec<_> = g.members.iter().map(|m| m.project.rel_path.as_str()).collect();
    assert_eq!(names, vec!["Copies/B", "Dragons/A", "Mixed/C"]);
    let c = g.members.iter().find(|m| m.project.rel_path == "Mixed/C").unwrap();
    assert_eq!((c.shared_files, c.model_files), (1, 2));
    // keeping A may trash B (identical) but never C, which has a model A lacks; C covers nobody
    let by = |rel: &str| g.members.iter().find(|m| m.project.rel_path == rel).unwrap();
    assert_eq!(by("Dragons/A").covers, vec![format!("{}:Copies/B", root.id)]);
    assert_eq!(by("Copies/B").covers, vec![format!("{}:Dragons/A", root.id)]);
    assert!(c.covers.is_empty());

    // without C the remaining pair is identical; the second run hashes nothing new
    fs::remove_dir_all(lib.path().join("Mixed")).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let report = engine.find_duplicates(|_| {}).unwrap();
    assert_eq!(report.hashed, 0);
    assert_eq!(report.groups.len(), 1);
    assert_eq!(report.groups[0].kind, DuplicateKind::Identical);
    assert_eq!(report.groups[0].members.len(), 2);
    // a renamed project keeps its hashes
    let a_id = format!("{}:Dragons/A", root.id);
    engine.rename_project(&a_id, "A2").unwrap();
    let report = engine.find_duplicates(|_| {}).unwrap();
    assert_eq!(report.hashed, 0);
    assert_eq!(report.groups[0].members.len(), 2);
}

#[test]
fn creator_suggestions_from_file_names_and_metadata() {
    use meshkeep_engine::hints::HintSource;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let write = |p: &str, bytes: &[u8]| {
        let path = lib.path().join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    };
    // three single-file projects share a file-name prefix; one carries a Printables shortcut;
    // one has a creator already; one has nothing to go on
    write("Dragons/Baby Rose/Cinderwing3D Baby Rose -23.stl", b"solid a");
    write("Dragons/Cinder Snake/Cinderwing3D Cinder Snake.stl", b"solid b");
    write("Dragons/Jellyfish/Cinderwing3D Baby Jellyfish.stl", b"solid c");
    write(
        "Dragons/Jellyfish/Baby Jellyfish.url",
        b"[InternetShortcut]\r\nURL=https://www.printables.com/@Cinderwing3D_1104478/models\r\n",
    );
    write("Other/Known/thing.stl", b"solid d");
    write("Other/Known/project.yaml", b"metadata:\n  title: Known\n  creator: Someone\n");
    write("Other/Mystery/mystery.stl", b"solid e");
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();

    let s = engine.creator_suggestions().unwrap();
    assert_eq!(s.groups.len(), 1, "{:?}", s.groups.iter().map(|g| &g.creator).collect::<Vec<_>>());
    let g = &s.groups[0];
    assert_eq!(g.creator, "Cinderwing3D");
    assert_eq!(g.projects.len(), 3);
    assert_eq!(s.without_hint, 1, "Mystery has nothing to go on; Known already has a creator");
    let jelly = g.projects.iter().find(|p| p.project.rel_path == "Dragons/Jellyfish").unwrap();
    assert_eq!(jelly.source, HintSource::SourceUrl, "the shortcut beats the file-name prefix");
    let rose = g.projects.iter().find(|p| p.project.rel_path == "Dragons/Baby Rose").unwrap();
    assert_eq!(rose.source, HintSource::Library);

    // per-project hints carry the link too; dismissing removes the creator hint everywhere
    let jelly_id = format!("{}:Dragons/Jellyfish", root.id);
    let h = engine.project_hints(&jelly_id).unwrap();
    assert_eq!(h.source_url[0].value, "https://www.printables.com/@Cinderwing3D_1104478/models");
    engine.dismiss_creator_hint(&jelly_id, "Cinderwing3D").unwrap();
    assert!(engine.project_hints(&jelly_id).unwrap().creator.is_empty());
    let s = engine.creator_suggestions().unwrap();
    assert_eq!(s.groups[0].projects.len(), 2);
    assert_eq!(s.dismissed, 1);
    // once the creator is set, the project leaves the list
    engine
        .update_metadata(
            &jelly_id,
            UpdateMetadata {
                creator: Some("Cinderwing3D".into()),
                ..Default::default()
            },
        )
        .unwrap();
    // Cinderwing3D is a known creator now: the two remaining files name it at their head
    let s = engine.creator_suggestions().unwrap();
    assert_eq!(s.groups[0].projects.len(), 2);
    assert_eq!(s.groups[0].projects[0].source, HintSource::KnownCreator);
}

#[test]
fn page_cover_is_opt_in_saved_inside_the_project_and_becomes_the_preview() {
    use meshkeep_engine::settings::NetworkSettings;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let write = |p: &str, bytes: &[u8]| {
        let path = lib.path().join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    };
    write("Rose/rose.stl", b"solid a");
    write(
        "Rose/project.yaml",
        b"metadata:\n  title: Rose\n  source_url: https://www.printables.com/model/1234567-baby-rose-dragon\n",
    );
    write("Lonely/x.stl", b"solid c");
    let mut engine = Engine::open(data.path()).unwrap();
    engine.set_page_fetcher(Box::new(|_| Ok(include_str!("fixtures/pages/printables.html").to_string())));
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = asked.clone();
    let answer = std::sync::Arc::new(std::sync::Mutex::new(vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]));
    let bytes = answer.clone();
    engine.set_image_fetcher(Box::new(move |url| {
        seen.lock().unwrap().push(url.to_string());
        Ok(bytes.lock().unwrap().clone())
    }));
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let rose = format!("{}:Rose", root.id);
    let lonely = format!("{}:Lonely", root.id);
    let cover = lib.path().join("Rose/.meshkeep/cover.jpg");

    // off by default: nothing is requested, nothing is written
    assert!(matches!(engine.set_page_thumbnail(&rose), Err(EngineError::PageFetchDisabled)));
    assert!(asked.lock().unwrap().is_empty());
    assert!(!cover.exists());
    engine.set_network_settings(NetworkSettings { fetch_model_pages: true }).unwrap();

    // the suggestion names the picture; asking for it saves the bytes and points the sidecar at them
    let s = engine.fetch_model_page(&rose).unwrap();
    assert_eq!(
        s.image.as_deref(),
        Some("https://media.printables.com/media/prints/1234567/images/1.jpg")
    );
    let p = engine.set_page_thumbnail(&rose).unwrap();
    assert_eq!(p.thumbnail.as_deref(), Some(".meshkeep/cover.jpg"));
    assert_eq!(asked.lock().unwrap().as_slice(), [s.image.clone().unwrap()]);
    assert_eq!(fs::read(&cover).unwrap(), [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]);
    assert!(
        p.files.iter().any(|f| f.rel_path == ".meshkeep/cover.jpg"),
        "the cover is an image of the project"
    );
    assert!(fs::read_to_string(lib.path().join("Rose/project.yaml"))
        .unwrap()
        .contains(".meshkeep/cover.jpg"));
    assert!(p.source_url.is_some(), "the rest of the sidecar is kept");

    // a picture of another type replaces the old file instead of leaving it behind
    *answer.lock().unwrap() = b"\x89PNG\r\n\x1a\nrest".to_vec();
    let p = engine.set_page_thumbnail(&rose).unwrap();
    assert_eq!(p.thumbnail.as_deref(), Some(".meshkeep/cover.png"));
    assert!(!cover.exists());

    // what is not a picture is refused and leaves the project as it was
    *answer.lock().unwrap() = b"<html>blocked</html>".to_vec();
    assert!(matches!(engine.set_page_thumbnail(&rose), Err(EngineError::PageFetch(_))));
    assert_eq!(engine.get_project(&rose).unwrap().thumbnail.as_deref(), Some(".meshkeep/cover.png"));
    assert!(
        matches!(engine.set_page_thumbnail(&lonely), Err(EngineError::PageFetch(_))),
        "no link, no picture"
    );

    // back to the automatic choice: the downloaded file goes with it
    let p = engine.set_thumbnail_image(&rose, None).unwrap();
    assert!(p.thumbnail.is_none());
    assert!(!lib.path().join("Rose/.meshkeep").exists());

    // a sidecar that cannot be written leaves the preview the project had: the captured view
    // stays, the downloaded picture is not left behind
    engine.set_view_thumbnail(&rose, b"\x89PNG\r\n\x1a\nview").unwrap();
    let yaml = lib.path().join("Rose/project.yaml");
    let good = fs::read(&yaml).unwrap();
    fs::write(&yaml, b"metadata: [not, a, mapping\n").unwrap();
    *answer.lock().unwrap() = vec![0xFF, 0xD8, 0xFF, 0xE0, 1];
    assert!(engine.set_page_thumbnail(&rose).is_err());
    assert!(lib.path().join("Rose/.meshkeep/preview.png").is_file());
    assert!(!cover.exists());
    fs::write(&yaml, good).unwrap();
    let p = engine.set_page_thumbnail(&rose).unwrap();
    assert_eq!(p.thumbnail.as_deref(), Some(".meshkeep/cover.jpg"));
    assert!(
        !lib.path().join("Rose/.meshkeep/preview.png").exists(),
        "now the capture is replaced"
    );
}

#[test]
fn model_pages_are_opt_in_cached_and_feed_the_hints() {
    use meshkeep_engine::hints::HintSource;
    use meshkeep_engine::settings::NetworkSettings;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let write = |p: &str, bytes: &[u8]| {
        let path = lib.path().join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    };
    write("Rose/rose.stl", b"solid a");
    write(
        "Rose/Baby Rose.url",
        b"[InternetShortcut]\r\nURL=https://www.printables.com/model/1234567-baby-rose-dragon\r\n",
    );
    write("Bins/bins.stl", b"solid b");
    write(
        "Bins/project.yaml",
        b"metadata:\n  title: Bins\n  source_url: https://www.thingiverse.com/thing:5212158\n",
    );
    write("Lonely/x.stl", b"solid c");
    let mut engine = Engine::open(data.path()).unwrap();
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = calls.clone();
    engine.set_page_fetcher(Box::new(move |url| {
        seen.lock().unwrap().push(url.to_string());
        Ok(if url.contains("printables") {
            include_str!("fixtures/pages/printables.html").to_string()
        } else {
            include_str!("fixtures/pages/thingiverse.html").to_string()
        })
    }));
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let rose = format!("{}:Rose", root.id);
    let bins = format!("{}:Bins", root.id);
    let lonely = format!("{}:Lonely", root.id);

    // off by default: nothing is requested
    assert!(matches!(engine.fetch_model_page(&rose), Err(EngineError::PageFetchDisabled)));
    assert!(calls.lock().unwrap().is_empty());
    engine.set_network_settings(NetworkSettings { fetch_model_pages: true }).unwrap();

    // the shortcut's link is used when the sidecar has none; the page becomes a suggestion
    let s = engine.fetch_model_page(&rose).unwrap();
    assert_eq!(s.creator.as_deref(), Some("Cinderwing3D"));
    assert_eq!(s.license.as_deref(), Some("CC-BY-NC-SA-4.0"));
    assert_eq!(s.title.as_deref(), Some("Baby Rose Dragon"));
    assert_eq!(s.new_tags.len(), 3, "no project carries these tags yet");
    assert!(!s.cached);
    assert!(engine.fetch_model_page(&rose).unwrap().cached, "second call comes from the cache");
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert!(matches!(engine.fetch_model_page(&lonely), Err(EngineError::PageFetch(_))));

    // the cached page now leads the hints and the creator suggestions
    let h = engine.project_hints(&rose).unwrap();
    assert_eq!(h.creator[0].source, HintSource::ModelPage);
    assert_eq!(h.license[0].value, "CC-BY-NC-SA-4.0");

    // batch: one request for Bins, Rose from the cache, Lonely has no link
    let mut ticks = Vec::new();
    let r = engine
        .fetch_model_pages(&[rose.clone(), bins.clone(), lonely.clone()], |p| ticks.push(p))
        .unwrap();
    assert_eq!((r.fetched, r.cached, r.no_link, r.failed.len()), (1, 1, 1, 0));
    assert_eq!(ticks.last().map(|p| (p.done, p.total)), Some((3, 3)));
    assert_eq!(calls.lock().unwrap().len(), 2);
    let cs = engine.creator_suggestions().unwrap();
    let names: Vec<_> = cs.groups.iter().map(|g| g.creator.as_str()).collect();
    assert!(names.contains(&"Cinderwing3D") && names.contains(&"zackfreedman"), "{names:?}");
    assert!(cs.groups.iter().all(|g| g.projects[0].source == HintSource::ModelPage));
}

#[test]
fn import_writes_hints_and_page_metadata_into_new_projects() {
    use meshkeep_engine::import::{ArchivePolicy, ImportRequest, ImportRequestItem};
    use meshkeep_engine::settings::NetworkSettings;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let drop = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Existing/part.stl"), 10);
    // a download with a readme naming the designer, license and model page
    touch(&drop.path().join("Rose/Cinderwing3D Baby Rose.stl"), 10);
    fs::write(
        drop.path().join("Rose/README.txt"),
        b"Designed by Cinderwing3D\nLicense: CC BY-NC-SA 4.0\nhttps://www.printables.com/model/1234567-baby-rose-dragon\n",
    )
    .unwrap();
    // a folder that already carries a sidecar: left alone
    touch(&drop.path().join("Bins/bins.stl"), 10);
    fs::write(drop.path().join("Bins/README.md"), b"by Zack Freedman, CC0\n").unwrap();
    fs::write(
        drop.path().join("Bins/project.yaml"),
        b"metadata:\n  title: Bins\n  creator: Someone Else\n",
    )
    .unwrap();
    // nothing to find here
    touch(&drop.path().join("Lonely/x.stl"), 10);

    let mut engine = Engine::open(data.path()).unwrap();
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = calls.clone();
    engine.set_page_fetcher(Box::new(move |url| {
        seen.lock().unwrap().push(url.to_string());
        Ok(include_str!("fixtures/pages/printables.html").to_string())
    }));
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();

    // staging already shows the hints, without extracting anything
    let items = engine.analyze_import(&[drop.path().join("Rose"), drop.path().join("Bins"), drop.path().join("Lonely")]);
    let rose_item = items.iter().find(|i| i.name == "Rose").unwrap();
    assert_eq!(rose_item.hints.creator.as_deref(), Some("Cinderwing3D"));
    assert_eq!(rose_item.hints.license.as_deref(), Some("CC-BY-NC-SA-4.0"));
    assert_eq!(
        rose_item.hints.source_url.as_deref(),
        Some("https://www.printables.com/model/1234567-baby-rose-dragon")
    );
    assert_eq!(
        items.iter().find(|i| i.name == "Bins").unwrap().hints.license.as_deref(),
        Some("CC0-1.0")
    );
    assert_eq!(items.iter().find(|i| i.name == "Lonely").unwrap().hints, Default::default());

    let req = |apply_hints, fetch_pages| ImportRequest {
        root_id: root.id.clone(),
        archive_policy: ArchivePolicy::Keep,
        apply_hints,
        fetch_pages,
        items: items
            .iter()
            .map(|i| ImportRequestItem {
                source: i.source.clone(),
                action: i.action,
                name: i.name.clone(),
            })
            .collect(),
    };

    // pages asked for while the setting is off: hints are written, no request leaves, one note
    let mut phases = Vec::new();
    let report = engine.execute_import(&req(true, true), |p| phases.push(p.phase)).unwrap();
    assert_eq!(report.projects.len(), 3);
    assert_eq!(report.pages_read, 0);
    assert_eq!(report.metadata_written, 1, "Rose only: Bins kept its sidecar, Lonely has nothing");
    assert!(calls.lock().unwrap().is_empty());
    assert!(
        report.warnings.iter().any(|w| w.contains("off in settings")),
        "{:?}",
        report.warnings
    );
    assert!(report.warnings.iter().any(|w| w.starts_with("Bins:")), "{:?}", report.warnings);
    assert!(phases.iter().any(|p| p == "copy") && phases.iter().any(|p| p == "metadata"));
    let rose = engine.get_project(&format!("{}:Rose", root.id)).unwrap();
    assert_eq!(rose.creator.as_deref(), Some("Cinderwing3D"));
    assert_eq!(rose.license.as_deref(), Some("CC-BY-NC-SA-4.0"));
    assert_eq!(
        rose.source_url.as_deref(),
        Some("https://www.printables.com/model/1234567-baby-rose-dragon")
    );
    assert_eq!(rose.title, "Rose", "no page: the folder name stays the title");
    let bins = engine.get_project(&format!("{}:Bins", root.id)).unwrap();
    assert_eq!(bins.creator.as_deref(), Some("Someone Else"));

    // with the setting on, a second import of the same download reads the page
    for n in ["Rose", "Bins", "Lonely"] {
        fs::remove_dir_all(lib.path().join(n)).unwrap();
    }
    engine.scan_root(&root.id, |_| {}).unwrap();
    engine.set_network_settings(NetworkSettings { fetch_model_pages: true }).unwrap();
    let report = engine.execute_import(&req(true, true), |_| {}).unwrap();
    assert_eq!(report.pages_read, 1);
    assert_eq!(report.metadata_written, 1);
    assert_eq!(calls.lock().unwrap().len(), 1);
    let rose = engine.get_project(&format!("{}:Rose", root.id)).unwrap();
    assert_eq!(rose.title, "Baby Rose Dragon");
    assert_eq!(rose.creator.as_deref(), Some("Cinderwing3D"));
    assert_eq!(rose.description.as_deref(), Some("An articulated print-in-place dragon."));
    assert_eq!(rose.tags, vec!["articulated", "dragon", "print in place"]);
    assert_eq!(rose.sidecar, SidecarState::Ok);
}

#[test]
fn a_chosen_image_or_a_captured_view_becomes_the_preview() {
    use meshkeep_engine::model::ThumbSource;
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63,
        0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60,
        0x82,
    ];
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Vase/vase.stl"), 4000);
    touch(&lib.path().join("Vase/photo.jpg"), 900);
    touch(&lib.path().join("Vase/notes.txt"), 10);
    // something else inside the app folder is never indexed
    fs::create_dir_all(lib.path().join("Vase/.meshkeep")).unwrap();
    fs::write(lib.path().join("Vase/.meshkeep/other.png"), TINY_PNG).unwrap();
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = format!("{}:Vase", root.id);
    let job = |engine: &Engine| engine.thumb_queue(10).unwrap().into_iter().find(|j| j.project_id == id).unwrap();
    assert_eq!(job(&engine).source, ThumbSource::Render, "largest model renders by default");
    assert!(!engine
        .get_project(&id)
        .unwrap()
        .files
        .iter()
        .any(|f| f.rel_path.starts_with(".meshkeep/")));

    // a photo of the project
    assert!(matches!(
        engine.set_thumbnail_image(&id, Some("notes.txt")),
        Err(EngineError::NotAllowed(_))
    ));
    let p = engine.set_thumbnail_image(&id, Some("photo.jpg")).unwrap();
    assert_eq!(p.thumbnail.as_deref(), Some("photo.jpg"));
    assert_eq!(p.sidecar, SidecarState::Ok);
    let j = job(&engine);
    assert_eq!((j.rel_path.as_str(), j.source), ("photo.jpg", ThumbSource::Image));
    let key = engine.store_thumbnail(&id, TINY_PNG).unwrap();
    assert!(engine.get_project(&id).unwrap().thumb.is_some());

    // a view captured in the viewer: saved inside the project, indexed only while referenced
    assert!(matches!(
        engine.set_view_thumbnail(&id, b"not a png"),
        Err(EngineError::NotAllowed(_))
    ));
    let p = engine.set_view_thumbnail(&id, TINY_PNG).unwrap();
    assert_eq!(p.thumbnail.as_deref(), Some(".meshkeep/preview.png"));
    assert!(lib.path().join("Vase/.meshkeep/preview.png").is_file());
    assert!(p
        .files
        .iter()
        .any(|f| f.rel_path == ".meshkeep/preview.png" && f.kind == meshkeep_engine::model::FileKind::Image));
    assert!(!p.files.iter().any(|f| f.rel_path == ".meshkeep/other.png"));
    assert!(p.thumb.is_none(), "the photo's cached PNG was dropped");
    assert!(engine.thumbnail_path(&key).is_err());
    let j = job(&engine);
    assert_eq!((j.rel_path.as_str(), j.source), (".meshkeep/preview.png", ThumbSource::Image));
    assert!(engine.resolve_file(&id, ".meshkeep/preview.png").is_ok());
    // a rescan keeps it
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(engine.get_project(&id).unwrap().thumbnail.as_deref(), Some(".meshkeep/preview.png"));

    // back to automatic: the capture is deleted, the model renders again
    let p = engine.set_thumbnail_image(&id, None).unwrap();
    assert!(p.thumbnail.is_none());
    assert!(!lib.path().join("Vase/.meshkeep/preview.png").exists());
    assert!(lib.path().join("Vase/.meshkeep/other.png").exists(), "only our own file goes");
    assert_eq!(job(&engine).source, ThumbSource::Render);
    let text = fs::read_to_string(lib.path().join("Vase/project.yaml")).unwrap();
    assert!(!text.contains("thumbnail"), "{text}");
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    use std::io::Write;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    let o = zip::write::SimpleFileOptions::default();
    for (name, body) in entries {
        zip.start_file(*name, o).unwrap();
        zip.write_all(body).unwrap();
    }
    zip.finish().unwrap();
}

/// LIB-9: a zip download becomes a project without being extracted; the app reads the
/// models from the archive, and the project can be unpacked and packed again.
#[test]
fn packed_projects_are_imported_read_unpacked_and_packed_again() {
    use meshkeep_engine::import::{ArchivePolicy, ImportAction, ImportRequest, ImportRequestItem};
    use meshkeep_engine::model::{FileKind, ThumbSource};
    use meshkeep_engine::packed::Located;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let downloads = tempfile::tempdir().unwrap();
    let clip: Vec<u8> = b"solid clip ".iter().cycle().take(4000).copied().collect();
    let big: Vec<u8> = b"solid big clip ".iter().cycle().take(9000).copied().collect();
    let zip_path = downloads.path().join("Cable Clip.zip");
    write_zip(
        &zip_path,
        &[
            ("Cable Clip/files/clip.stl", &clip),
            ("Cable Clip/files/clip_big.stl", &big),
            (
                "Cable Clip/README.txt",
                b"Designed by PrintTools\nLicense: CC0\nhttps://www.printables.com/model/4242-cable-clip\n",
            ),
            ("Cable Clip/photo.jpg", b"jpegbytes"),
            ("__MACOSX/Cable Clip/._clip.stl", b"junk"),
        ],
    );
    write_zip(&downloads.path().join("Docs only.zip"), &[("readme.txt", b"no models here")]);
    fs::write(downloads.path().join("loose.stl"), b"solid loose").unwrap();
    // the same model already sits in the library, extracted
    fs::create_dir_all(lib.path().join("Loose Clip")).unwrap();
    fs::write(lib.path().join("Loose Clip/clip.stl"), &clip).unwrap();

    let mut engine = Engine::open(data.path()).unwrap();
    engine.set_deleter(std::sync::Arc::new(|p: &Path| {
        if p.is_dir() {
            fs::remove_dir_all(p)
        } else {
            fs::remove_file(p)
        }
    }));
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let item = |source: &Path, action, name: &str| ImportRequestItem {
        source: source.to_path_buf(),
        action,
        name: name.to_string(),
    };
    let request = |policy, items| ImportRequest {
        root_id: root.id.clone(),
        archive_policy: policy,
        apply_hints: true,
        fetch_pages: false,
        items,
    };

    // only a zip with models can stay packed; a refused item leaves its source alone
    let report = engine
        .execute_import(
            &request(
                ArchivePolicy::Trash,
                vec![
                    item(&downloads.path().join("Docs only.zip"), ImportAction::Packed, "Docs only"),
                    item(&downloads.path().join("loose.stl"), ImportAction::Packed, "Loose"),
                ],
            ),
            |_| {},
        )
        .unwrap();
    assert!(report.projects.is_empty());
    assert_eq!(report.errors.len(), 2, "{:?}", report.errors);
    assert!(report.errors[0].contains("holds no model files"));
    assert!(report.errors[1].contains("only zip archives"));
    assert!(downloads.path().join("Docs only.zip").is_file());
    assert!(!lib.path().join("Docs only").exists());
    assert!(!lib.path().join(".meshkeep-import").exists());

    // the real one: moved into the library as it is, described from the readme inside
    let report = engine
        .execute_import(
            &request(ArchivePolicy::Trash, vec![item(&zip_path, ImportAction::Packed, "Cable Clip")]),
            |_| {},
        )
        .unwrap();
    assert_eq!(report.projects, vec!["Cable Clip"]);
    assert_eq!(report.packed, vec!["Cable Clip"]);
    assert_eq!(report.errors, Vec::<String>::new());
    assert_eq!(report.metadata_written, 1, "{:?}", report.warnings);
    assert!(!zip_path.exists(), "the archive moved into the project");
    let dir = lib.path().join("Cable Clip");
    let mut on_disk: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    on_disk.sort();
    assert_eq!(on_disk, vec!["Cable Clip.zip", "project.yaml"], "nothing was extracted");
    let yaml = fs::read_to_string(dir.join("project.yaml")).unwrap();
    assert!(yaml.contains("packed: Cable Clip.zip"), "{yaml}");
    assert!(yaml.contains("schema: 1"), "{yaml}");

    let id = format!("{}:Cable Clip", root.id);
    let p = engine.get_project(&id).unwrap();
    assert_eq!(p.packed.as_deref(), Some("Cable Clip.zip"));
    assert_eq!(p.creator.as_deref(), Some("PrintTools"));
    assert_eq!(p.license.as_deref(), Some("CC0-1.0"));
    assert_eq!(p.source_url.as_deref(), Some("https://www.printables.com/model/4242-cable-clip"));
    assert_eq!(p.model_count, 2);
    let rels: Vec<&str> = p.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(
        rels,
        vec![
            "Cable Clip.zip",
            "Cable Clip.zip/Cable Clip/README.txt",
            "Cable Clip.zip/Cable Clip/files/clip.stl",
            "Cable Clip.zip/Cable Clip/files/clip_big.stl",
            "Cable Clip.zip/Cable Clip/photo.jpg",
        ]
    );
    let entry = p.files.iter().find(|f| f.name == "clip_big.stl").unwrap();
    assert_eq!((entry.kind, entry.size), (FileKind::Model, 9000), "the uncompressed size");
    assert_eq!(
        p.total_bytes,
        fs::metadata(dir.join("Cable Clip.zip")).unwrap().len(),
        "what the folder holds on disk"
    );
    let summary = engine
        .list_projects(&ListQuery::default())
        .unwrap()
        .into_iter()
        .find(|s| s.id == id)
        .unwrap();
    assert_eq!(summary.packed.as_deref(), Some("Cable Clip.zip"));

    // bytes come straight from the archive: for the viewer, the preview queue and other programs
    let big_rel = "Cable Clip.zip/Cable Clip/files/clip_big.stl";
    let loc = engine.locate(&id, big_rel).unwrap();
    assert!(matches!(loc, Located::Packed { .. }));
    assert_eq!(loc.read().unwrap(), big);
    let opened = loc.materialize(&engine.opened_cache_dir()).unwrap();
    assert_eq!(fs::read(&opened).unwrap(), big);
    assert!(opened.starts_with(data.path()));
    let job = engine.thumb_queue(10).unwrap().into_iter().find(|j| j.project_id == id).unwrap();
    assert_eq!(
        (job.rel_path.as_str(), job.source),
        (big_rel, ThumbSource::Render),
        "the largest model"
    );
    assert!(engine.locate(&id, "Cable Clip.zip/../../secret").is_err());
    assert!(engine.locate(&id, "Cable Clip.zip/nope.stl").unwrap().read().is_err());
    // an entry has no path of its own: no deleting or moving single files of a packed project
    assert!(matches!(engine.resolve_file(&id, big_rel), Err(EngineError::NotAllowed(_))));
    assert!(matches!(engine.delete_file(&id, big_rel), Err(EngineError::NotAllowed(_))));
    assert!(matches!(engine.delete_file(&id, "Cable Clip.zip"), Err(EngineError::NotAllowed(_))));
    assert!(dir.join("Cable Clip.zip").is_file());
    // the readme inside the archive still feeds the hints
    let h = engine.project_hints(&id).unwrap();
    assert!(h.creator.iter().any(|c| c.value == "PrintTools"));

    // a packed model and its extracted twin are found as duplicates
    let dup = engine.find_duplicates(|_| {}).unwrap();
    assert_eq!(dup.groups.len(), 1);
    let ids: Vec<&str> = dup.groups[0].members.iter().map(|m| m.project.id.as_str()).collect();
    assert!(ids.contains(&id.as_str()) && ids.contains(&format!("{}:Loose Clip", root.id).as_str()));

    // a rescan does not open an unchanged archive: garbage with the old size and time still lists
    let archive = dir.join("Cable Clip.zip");
    let original = fs::read(&archive).unwrap();
    let stamp = fs::metadata(&archive).unwrap().modified().unwrap();
    fs::write(&archive, vec![0u8; original.len()]).unwrap();
    fs::File::options().write(true).open(&archive).unwrap().set_modified(stamp).unwrap();
    let scan = engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(engine.get_project(&id).unwrap().model_count, 2, "{:?}", scan.warnings);
    // once it changes, it is read again, and an unreadable archive is reported, not hidden
    fs::File::options()
        .write(true)
        .open(&archive)
        .unwrap()
        .set_modified(stamp + std::time::Duration::from_secs(5))
        .unwrap();
    let scan = engine.scan_root(&root.id, |_| {}).unwrap();
    assert!(scan.warnings.iter().any(|w| w.contains("could not be read")), "{:?}", scan.warnings);
    assert_eq!(engine.get_project(&id).unwrap().model_count, 0);
    fs::write(&archive, &original).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(engine.get_project(&id).unwrap().model_count, 2);

    // unpack: nothing is overwritten
    fs::create_dir_all(dir.join("files")).unwrap();
    fs::write(dir.join("files/clip.stl"), b"in the way").unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert!(matches!(
        engine.unpack_project(&id, false, &mut |_| {}),
        Err(EngineError::AlreadyExists(_))
    ));
    assert_eq!(fs::read(dir.join("files/clip.stl")).unwrap(), b"in the way");
    assert!(!dir.join("README.txt").exists(), "nothing was written before the refusal");
    fs::remove_dir_all(dir.join("files")).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();

    // unpack for real: the bundle's wrapper folder is stripped, the archive goes to the trash
    let mut steps = Vec::new();
    let (p, notes) = engine.unpack_project(&id, false, &mut |s| steps.push((s.phase, s.name))).unwrap();
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(steps.len(), 4);
    assert!(steps.iter().all(|(phase, _)| phase == "unpack"));
    assert_eq!(p.packed, None);
    assert_eq!(p.creator.as_deref(), Some("PrintTools"), "metadata stays");
    let rels: Vec<&str> = p.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(rels, vec!["README.txt", "files/clip.stl", "files/clip_big.stl", "photo.jpg"]);
    assert_eq!(fs::read(dir.join("files/clip_big.stl")).unwrap(), big);
    assert!(!archive.exists());
    assert!(!dir.join(".meshkeep").exists(), "the staging folder is gone");
    assert!(!fs::read_to_string(dir.join("project.yaml")).unwrap().contains("packed"));
    assert!(matches!(
        engine.unpack_project(&id, false, &mut |_| {}),
        Err(EngineError::NotAllowed(_))
    ));

    // pack: models go into <folder>.zip, verified against the disk; other files stay loose
    let before = p.total_bytes;
    let mut phases = Vec::new();
    let (p, notes) = engine.pack_project(&id, &mut |s| phases.push(s.phase)).unwrap();
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(phases, vec!["pack", "pack", "verify"]);
    assert_eq!(p.packed.as_deref(), Some("Cable Clip.zip"));
    let rels: Vec<&str> = p.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(
        rels,
        vec![
            "Cable Clip.zip",
            "Cable Clip.zip/files/clip.stl",
            "Cable Clip.zip/files/clip_big.stl",
            "README.txt",
            "photo.jpg"
        ]
    );
    assert!(!dir.join("files").exists(), "the emptied folder is gone");
    assert!(p.total_bytes < before, "{} < {before}", p.total_bytes);
    assert_eq!(engine.locate(&id, "Cable Clip.zip/files/clip.stl").unwrap().read().unwrap(), clip);
    assert!(!dir.join("Cable Clip.zip.tmp").exists());
    assert!(
        matches!(engine.pack_project(&id, &mut |_| {}), Err(EngineError::NotAllowed(_))),
        "packed already"
    );

    // and back, keeping the archive: the layout is the one it was packed from
    let report = engine.unpack_projects(&[id.clone(), format!("{}:Loose Clip", root.id)], true, |_| {});
    assert_eq!(report.projects.len(), 1);
    assert_eq!(report.failed.len(), 1, "Loose Clip is not packed");
    let p = &report.projects[0];
    let rels: Vec<&str> = p.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(
        rels,
        vec!["Cable Clip.zip", "README.txt", "files/clip.stl", "files/clip_big.stl", "photo.jpg"]
    );
    assert_eq!(p.packed, None);
    assert_eq!(p.files[0].kind, FileKind::Attachment, "kept as an attachment");

    // batch pack reports what it saved and what it could not do
    fs::create_dir_all(lib.path().join("Docs")).unwrap();
    fs::write(lib.path().join("Docs/project.yaml"), b"metadata:\n  title: Docs\n").unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let report = engine.pack_projects(&[format!("{}:Loose Clip", root.id), format!("{}:Docs", root.id)], |_| {});
    assert_eq!(report.projects.len(), 1);
    assert_eq!(report.projects[0].packed.as_deref(), Some("Loose Clip.zip"));
    assert!(report.bytes_after < report.bytes_before);
    assert!(report.failed[0].message.contains("no model files"));

    // a copy instead of a move when the archive is to stay where it is
    write_zip(&downloads.path().join("Stay.zip"), &[("part.stl", b"solid part")]);
    let report = engine
        .execute_import(
            &request(
                ArchivePolicy::Leave,
                vec![item(&downloads.path().join("Stay.zip"), ImportAction::Packed, "Stay")],
            ),
            |_| {},
        )
        .unwrap();
    assert_eq!(report.packed, vec!["Stay"]);
    assert!(downloads.path().join("Stay.zip").is_file());
    assert!(lib.path().join("Stay/Stay.zip").is_file());
    assert_eq!(engine.get_project(&format!("{}:Stay", root.id)).unwrap().model_count, 1);
}

/// VIEW-8: every model file of a project has a preview of its own, cached for the file as
/// it is; previews follow the project and go when the file goes.
#[test]
fn every_model_file_gets_its_own_preview() {
    use meshkeep_engine::model::{FileThumb, ThumbLocation};
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63,
        0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60,
        0x82,
    ];
    let thumb = |rel: &str, key: Option<&String>, failed: bool| FileThumb {
        rel_path: rel.to_string(),
        key: key.cloned(),
        failed,
    };
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Kit/body.stl"), 4000);
    touch(&lib.path().join("Kit/lid.stl"), 900);
    touch(&lib.path().join("Kit/readme.txt"), 10);
    // a slicer project: the page's cover photo and the slicer's rendering of the plate
    let cover = [TINY_PNG, b"cover".as_slice()].concat();
    write_zip(
        &lib.path().join("Kit/plate.3mf"),
        &[
            ("3D/3dmodel.model", b"<model/>"),
            ("Auxiliaries/.thumbnails/thumbnail_middle.png", &cover),
            ("Metadata/plate_1.png", TINY_PNG),
        ],
    );
    touch(&lib.path().join("Solo/solo.stl"), 500);
    write_zip(
        &lib.path().join("Packed/Packed.zip"),
        &[("parts/a.stl", b"solid a"), ("parts/b.stl", b"solid b")],
    );
    fs::write(lib.path().join("Packed/project.yaml"), "schema: 1\npacked: Packed.zip\n").unwrap();

    let mut engine = Engine::open(data.path()).unwrap();
    engine.set_deleter(std::sync::Arc::new(|p: &Path| {
        if p.is_dir() {
            fs::remove_dir_all(p)
        } else {
            fs::remove_file(p)
        }
    }));
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = format!("{}:Kit", root.id);
    assert!(engine.file_thumbs(&id).unwrap().is_empty(), "nothing is rendered yet");
    assert!(engine.file_thumbs("nope").is_err());

    // only model files of the project have previews, and only PNGs are stored
    assert!(matches!(
        engine.store_file_thumbnail(&id, "readme.txt", TINY_PNG),
        Err(EngineError::NotAllowed(_))
    ));
    assert!(matches!(
        engine.store_file_thumbnail(&id, "missing.stl", TINY_PNG),
        Err(EngineError::NotAllowed(_))
    ));
    assert!(engine.store_file_thumbnail(&id, "lid.stl", b"not a png").is_err());

    let lid = engine.store_file_thumbnail(&id, "lid.stl", TINY_PNG).unwrap();
    let lid_png = engine.thumbnail_path(&lid).unwrap();
    assert!(lid_png.starts_with(data.path()) && lid_png.is_file());
    // a 3MF shows the slicer's rendering of the file, not the cover of the model page
    let plate = engine.store_embedded_file_thumbnail(&id, "plate.3mf").unwrap();
    assert_eq!(fs::read(engine.thumbnail_path(&plate).unwrap()).unwrap(), TINY_PNG);
    assert_ne!(plate, lid);
    // nothing to take out of an STL: the frontend renders it, and here that fails
    assert!(engine.store_embedded_file_thumbnail(&id, "body.stl").is_err());
    engine.file_thumbnail_failed(&id, "body.stl", "not a mesh").unwrap();
    assert_eq!(
        engine.file_thumbs(&id).unwrap(),
        vec![
            thumb("body.stl", None, true),
            thumb("lid.stl", Some(&lid), false),
            thumb("plate.3mf", Some(&plate), false)
        ]
    );
    // the project's own preview is a different picture under a different name
    let own = engine.store_embedded_thumbnail(&id).unwrap();
    assert_ne!(own, plate);
    assert_eq!(fs::read(engine.thumbnail_path(&own).unwrap()).unwrap(), cover);

    // a project preview rendered from a model stands in for that file: no second rendering
    let solo = format!("{}:Solo", root.id);
    assert!(engine.file_thumbs(&solo).unwrap().is_empty());
    let solo_key = engine.store_thumbnail(&solo, TINY_PNG).unwrap();
    assert_eq!(engine.file_thumbs(&solo).unwrap(), vec![thumb("solo.stl", Some(&solo_key), false)]);

    // entries of a packed project are files like any other
    let packed = format!("{}:Packed", root.id);
    let a = engine.store_file_thumbnail(&packed, "Packed.zip/parts/a.stl", TINY_PNG).unwrap();
    assert!(engine.store_embedded_file_thumbnail(&packed, "Packed.zip/parts/b.stl").is_err());
    assert_eq!(
        engine.file_thumbs(&packed).unwrap(),
        vec![thumb("Packed.zip/parts/a.stl", Some(&a), false)]
    );
    let a_png = engine.thumbnail_path(&a).unwrap();
    engine.unpack_project(&packed, false, &mut |_| {}).unwrap();
    assert!(
        engine.file_thumbs(&packed).unwrap().is_empty(),
        "the entry is a file of its own now"
    );
    assert!(!a_png.exists());

    // a changed file is rendered again (under the same name), a failure is forgotten too
    touch(&lib.path().join("Kit/lid.stl"), 1200);
    touch(&lib.path().join("Kit/body.stl"), 4100);
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(engine.file_thumbs(&id).unwrap(), vec![thumb("plate.3mf", Some(&plate), false)]);
    assert_eq!(engine.store_file_thumbnail(&id, "lid.stl", TINY_PNG).unwrap(), lid);

    // a deleted file takes its preview along
    engine.delete_file(&id, "lid.stl").unwrap();
    assert_eq!(engine.file_thumbs(&id).unwrap(), vec![thumb("plate.3mf", Some(&plate), false)]);
    assert!(!lid_png.exists());

    // previews follow a renamed project; the next rendering replaces the old picture
    let renamed = engine.rename_project(&id, "Kit 2").unwrap();
    assert_eq!(
        engine.file_thumbs(&renamed.id).unwrap(),
        vec![thumb("plate.3mf", Some(&plate), false)]
    );
    let plate_png = engine.thumbnail_path(&plate).unwrap();
    let plate2 = engine.store_embedded_file_thumbnail(&renamed.id, "plate.3mf").unwrap();
    assert_ne!(plate2, plate);
    assert!(!plate_png.exists());

    // "render again" covers the files as well
    engine.reset_thumbnail(&renamed.id).unwrap();
    assert!(engine.file_thumbs(&renamed.id).unwrap().is_empty());
    assert!(engine.thumbnail_path(&plate2).is_err());

    // previews kept inside the project folder
    engine.set_thumb_location(ThumbLocation::Project).unwrap();
    let body = engine.store_file_thumbnail(&renamed.id, "body.stl", TINY_PNG).unwrap();
    let in_project = lib.path().join("Kit 2/.cache/thumbs").join(&body);
    assert!(in_project.is_file());
    assert_eq!(engine.thumbnail_path(&body).unwrap(), in_project);
    assert!(engine
        .get_project(&renamed.id)
        .unwrap()
        .files
        .iter()
        .all(|f| !f.rel_path.starts_with(".cache")));
    engine.clear_thumbnails().unwrap();
    assert!(engine.file_thumbs(&renamed.id).unwrap().is_empty());
    assert!(!lib.path().join("Kit 2/.cache").exists());
    engine.set_thumb_location(ThumbLocation::AppData).unwrap();

    // a deleted project leaves nothing in the cache; what belongs to nothing goes on the next start
    let body = engine.store_file_thumbnail(&renamed.id, "body.stl", TINY_PNG).unwrap();
    let body_png = engine.thumbnail_path(&body).unwrap();
    let solo_key = engine.store_thumbnail(&solo, TINY_PNG).unwrap();
    engine.delete_project(&renamed.id).unwrap();
    assert!(!body_png.exists());
    let orphan = data.path().join("thumbs/0123456789abcdef01234567.png");
    fs::write(&orphan, TINY_PNG).unwrap();
    let stranger = data.path().join("thumbs/notes.txt");
    fs::write(&stranger, "not ours").unwrap();
    drop(engine);
    let engine = Engine::open(data.path()).unwrap();
    assert!(!orphan.exists());
    assert!(stranger.is_file());
    assert!(engine.thumbnail_path(&solo_key).unwrap().is_file());
}

fn plain_deleter(engine: &mut Engine) {
    engine.set_deleter(std::sync::Arc::new(|p: &Path| {
        if p.is_dir() {
            fs::remove_dir_all(p)
        } else {
            fs::remove_file(p)
        }
    }));
}

/// #71: packing leaves no empty folder behind, and touches nothing else.
#[test]
fn packing_removes_empty_folders_and_only_those() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    #[cfg_attr(not(unix), allow(unused_variables))] // the target of the link below
    let elsewhere = tempfile::tempdir().unwrap();
    let kit = lib.path().join("Kit");
    touch(&kit.join("kit.stl"), 300);
    touch(&kit.join("parts/left/a.stl"), 400);
    touch(&kit.join("parts/right/deep/b.stl"), 500);
    touch(&kit.join("mixed/c.stl"), 600);
    touch(&kit.join("mixed/notes.txt"), 10);
    touch(&kit.join("images/photo.jpg"), 20);
    touch(&kit.join("sliced/kit.gcode"), 30); // ignored by the scanner, not the app's to remove
    fs::create_dir_all(kit.join("was/empty/before")).unwrap();
    // empty folders inside what the scanner skips are not the pack's business
    fs::create_dir_all(kit.join(".git/refs/tags")).unwrap();
    fs::create_dir_all(kit.join(".cache/thumbs")).unwrap();
    // nor is anything outside the project
    touch(&lib.path().join("Other/other.stl"), 100);
    fs::create_dir_all(lib.path().join("Other/hollow")).unwrap();
    fs::create_dir_all(lib.path().join("Hollow")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(elsewhere.path(), kit.join("link")).unwrap();

    let mut engine = Engine::open(data.path()).unwrap();
    plain_deleter(&mut engine);
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = format!("{}:Kit", root.id);

    let (p, notes) = engine.pack_project(&id, &mut |_| {}).unwrap();
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(p.packed.as_deref(), Some("Kit.zip"));

    assert!(!kit.join("parts").exists(), "nested folders the models left are gone, parents too");
    assert!(!kit.join("was").exists(), "folders that were empty before go as well");
    assert!(!kit.join("mixed/c.stl").exists());
    assert!(kit.join("mixed/notes.txt").is_file(), "a folder with a kept file stays");
    assert!(kit.join("images/photo.jpg").is_file());
    assert!(kit.join("sliced/kit.gcode").is_file(), "ignored files keep their folder");
    assert!(kit.join(".git/refs/tags").is_dir(), "ignored folders are not entered");
    assert!(kit.join(".cache/thumbs").is_dir(), "nor the app's own");
    assert!(kit.join("Kit.zip").is_file() && kit.join("project.yaml").is_file());
    assert!(lib.path().join("Other/hollow").is_dir(), "other projects are untouched");
    assert!(lib.path().join("Hollow").is_dir());
    #[cfg(unix)]
    {
        assert!(kit.join("link").is_symlink(), "links are neither followed nor removed");
        assert!(elsewhere.path().is_dir());
    }

    // a project whose every model sat in subfolders keeps its own folder
    touch(&lib.path().join("Bundle/files/x.stl"), 100);
    touch(&lib.path().join("Bundle/stl/y.stl"), 100);
    engine.scan_root(&root.id, |_| {}).unwrap();
    let bundle = format!("{}:Bundle", root.id);
    engine.pack_project(&bundle, &mut |_| {}).unwrap();
    let left: Vec<String> = fs::read_dir(lib.path().join("Bundle"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(left.contains(&"Bundle.zip".to_string()) && left.contains(&"project.yaml".to_string()));
}

/// #71: a folder that cannot be emptied or removed does not undo the pack.
#[test]
fn packing_survives_a_folder_that_cannot_be_removed() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let kit = lib.path().join("Kit");
    touch(&kit.join("kit.stl"), 300);
    touch(&kit.join("parts/left/a.stl"), 400);
    touch(&kit.join("parts/right/b.stl"), 500);

    let mut engine = Engine::open(data.path()).unwrap();
    engine.set_deleter(std::sync::Arc::new(|p: &Path| {
        if p.ends_with("b.stl") {
            Err(std::io::Error::other("in use"))
        } else {
            fs::remove_file(p)
        }
    }));
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = format!("{}:Kit", root.id);

    let (p, notes) = engine.pack_project(&id, &mut |_| {}).unwrap();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(p.packed.as_deref(), Some("Kit.zip"));
    assert!(!kit.join("parts/left").exists());
    assert!(kit.join("parts/right/b.stl").is_file(), "the file that stayed keeps its folder");
    assert!(engine.locate(&id, "Kit.zip/parts/right/b.stl").is_ok());
}

/// #71: the folders a pack removed come back with their files on unpack.
#[test]
fn unpacking_restores_the_folders_packing_removed() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let kit = lib.path().join("Kit");
    fs::create_dir_all(kit.join("parts/right/deep")).unwrap();
    fs::create_dir_all(kit.join("parts/left")).unwrap();
    fs::write(kit.join("kit.stl"), b"solid kit").unwrap();
    fs::write(kit.join("parts/left/a.stl"), b"solid a").unwrap();
    fs::write(kit.join("parts/right/deep/b.stl"), b"solid b").unwrap();
    fs::write(kit.join("readme.txt"), b"hello").unwrap();
    fs::create_dir_all(kit.join("spare")).unwrap();

    let mut engine = Engine::open(data.path()).unwrap();
    plain_deleter(&mut engine);
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = format!("{}:Kit", root.id);
    let loose: Vec<String> = engine.get_project(&id).unwrap().files.into_iter().map(|f| f.rel_path).collect();

    engine.pack_project(&id, &mut |_| {}).unwrap();
    assert!(!kit.join("parts").exists() && !kit.join("spare").exists());

    let (p, notes) = engine.unpack_project(&id, false, &mut |_| {}).unwrap();
    assert!(notes.is_empty(), "{notes:?}");
    assert_eq!(p.packed, None);
    let rels: Vec<String> = p.files.into_iter().map(|f| f.rel_path).collect();
    assert_eq!(rels, loose, "the same files in the same places");
    assert_eq!(rels, vec!["kit.stl", "parts/left/a.stl", "parts/right/deep/b.stl", "readme.txt"]);
    assert_eq!(fs::read(kit.join("parts/left/a.stl")).unwrap(), b"solid a");
    assert_eq!(fs::read(kit.join("parts/right/deep/b.stl")).unwrap(), b"solid b");
    assert!(!kit.join("Kit.zip").exists());
    assert!(!kit.join(".meshkeep").exists(), "no staging folder left");
    assert!(!kit.join("spare").exists(), "a folder that held nothing is not part of the archive");
}

/// LIB-3: a watcher sees nothing while the app is closed. At the next start the watched
/// roots are read again; until then (and for manual and polled roots) an access that finds
/// a folder or file gone names the root to read again.
#[test]
fn changes_made_while_the_app_was_closed_are_caught_up() {
    use meshkeep_engine::SharedEngine;

    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let manual_lib = tempfile::tempdir().unwrap();
    let polled_lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Toys/Foo/foo.stl"), 100);
    touch(&lib.path().join("Toys/Bar/bar.stl"), 100);
    touch(&lib.path().join("Toys/Bar/extra.stl"), 100);
    touch(&manual_lib.path().join("Thing/thing.stl"), 100);
    touch(&polled_lib.path().join("Other/other.stl"), 100);

    let (root, foo_id, bar_id);
    {
        let mut engine = Engine::open(data.path()).unwrap();
        root = engine.add_root(lib.path(), SyncMode::Watch).unwrap();
        let manual = engine.add_root(manual_lib.path(), SyncMode::Manual).unwrap();
        let polled = engine.add_root(polled_lib.path(), SyncMode::Poll).unwrap();
        for id in [&root.id, &manual.id, &polled.id] {
            engine.scan_root(id, |_| {}).unwrap();
        }
        let list = engine.list_projects(&ListQuery::default()).unwrap();
        foo_id = list.iter().find(|p| p.title == "Foo").unwrap().id.clone();
        bar_id = list.iter().find(|p| p.title == "Bar").unwrap().id.clone();
        assert_eq!(engine.stale_root(&foo_id, None), None, "nothing is missing yet");
        assert_eq!(engine.stale_root(&bar_id, Some("extra.stl")), None);
    }

    // the app is closed: a folder is renamed, a file deleted, a project added
    fs::rename(lib.path().join("Toys/Foo"), lib.path().join("Toys/Renamed")).unwrap();
    fs::remove_file(lib.path().join("Toys/Bar/extra.stl")).unwrap();
    touch(&lib.path().join("Toys/New/new.stl"), 100);

    let shared = SharedEngine::new(Engine::open(data.path()).unwrap());
    {
        let engine = shared.lock().unwrap();
        assert_eq!(
            engine.roots_to_catch_up(),
            std::slice::from_ref(&root.id),
            "only the watched root; polled ones come due, manual ones wait"
        );
        assert_eq!(engine.watched_roots(), [(root.id.clone(), root.path.clone())]);
        // the index still has the old picture, and says which root to read again
        assert_eq!(engine.get_project(&foo_id).unwrap().title, "Foo");
        assert_eq!(engine.stale_root(&foo_id, None), Some(root.id.clone()), "the folder is gone");
        assert_eq!(engine.stale_root(&bar_id, None), None, "this folder is there");
        assert_eq!(
            engine.stale_root(&bar_id, Some("extra.stl")),
            Some(root.id.clone()),
            "an indexed file is gone"
        );
        assert_eq!(engine.stale_root(&bar_id, Some("bar.stl")), None);
        assert_eq!(
            engine.stale_root(&bar_id, Some("never-indexed.stl")),
            None,
            "not a file of the project"
        );
        assert_eq!(engine.stale_root("no-such-project", None), None);
    }

    let mut seen = 0;
    let report = shared.scan_root(&root.id, "startup", |p| seen = p.projects_found).unwrap();
    assert_eq!((report.projects, seen), (3, 3));
    {
        let mut engine = shared.lock().unwrap();
        let titles: Vec<String> = engine
            .list_projects(&ListQuery {
                root_id: Some(root.id.clone()),
                ..Default::default()
            })
            .unwrap()
            .into_iter()
            .map(|p| p.title)
            .collect();
        assert_eq!(titles.len(), 3);
        for t in ["Bar", "New", "Renamed"] {
            assert!(titles.iter().any(|x| x == t), "{t} in {titles:?}");
        }
        assert!(matches!(engine.get_project(&foo_id), Err(EngineError::ProjectNotFound(_))));
        assert_eq!(engine.get_project(&bar_id).unwrap().files.len(), 1);
        assert_eq!(
            engine.stale_root(&bar_id, Some("extra.stl")),
            None,
            "no longer a file of the project"
        );
        let roots = engine.roots().unwrap();
        let scanned = roots.iter().find(|r| r.id == root.id).unwrap();
        assert_eq!(scanned.last_scan.as_ref().unwrap().trigger, "startup");
        assert_eq!(
            engine.list_projects(&ListQuery::default()).unwrap().len(),
            5,
            "the other roots are untouched"
        );
    }

    // an offline root is not "changed outside the app": its projects stay (LIB-5)
    drop(lib);
    {
        let engine = shared.lock().unwrap();
        assert_eq!(engine.stale_root(&bar_id, None), None);
        assert_eq!(engine.stale_root(&bar_id, Some("bar.stl")), None);
    }
    assert!(matches!(
        shared.scan_root(&root.id, "startup", |_| {}),
        Err(EngineError::RootOffline(_))
    ));
    let engine = shared.lock().unwrap();
    assert!(engine.get_project(&bar_id).unwrap().offline);
}

/// The walk of a scan runs without the engine lock. If the index was written meanwhile, the
/// walk may be older than the index: the root is read again instead of overwriting it.
#[test]
fn a_scan_whose_walk_the_index_overtook_reads_the_root_again() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("A/a.stl"), 100);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Watch).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let a_id = engine.list_projects(&ListQuery::default()).unwrap()[0].id.clone();

    // nothing written in between: the walk is used as it is
    let job = engine.scan_job(&root.id, "startup").unwrap();
    let walk = job.walk(|_| {});
    touch(&lib.path().join("B/b.stl"), 100);
    assert_eq!(engine.finish_scan(job, walk).unwrap().projects, 1, "B appeared after the walk");

    // an edit in between: the walk (which saw neither the edit nor C) is not trusted
    let job = engine.scan_job(&root.id, "startup").unwrap();
    let walk = job.walk(|_| {});
    engine
        .update_metadata(
            &a_id,
            UpdateMetadata {
                creator: Some("Lena".into()),
                ..Default::default()
            },
        )
        .unwrap();
    touch(&lib.path().join("C/c.stl"), 100);
    assert_eq!(engine.finish_scan(job, walk).unwrap().projects, 3, "read again: A, B and C");
    assert_eq!(
        engine.get_project(&a_id).unwrap().creator.as_deref(),
        Some("Lena"),
        "the edit is not lost"
    );

    // changed scan settings count as well
    let job = engine.scan_job(&root.id, "startup").unwrap();
    let walk = job.walk(|_| {});
    engine.set_ignore_patterns(vec!["C".into()]).unwrap();
    assert_eq!(engine.finish_scan(job, walk).unwrap().projects, 2, "C is ignored now");

    // a root removed during the walk is not put back
    let job = engine.scan_job(&root.id, "startup").unwrap();
    let walk = job.walk(|_| {});
    engine.remove_root(&root.id).unwrap();
    assert!(matches!(engine.finish_scan(job, walk), Err(EngineError::RootNotFound(_))));
    assert!(engine.list_projects(&ListQuery::default()).unwrap().is_empty());
}

/// LIB-5 for the scans the app starts by itself: a root that drops out while it is read, or
/// a share that is not mounted and leaves an empty mount point, keeps its projects.
#[test]
fn a_root_that_is_gone_or_empty_keeps_its_projects() {
    use meshkeep_engine::model::RootStatus;
    use meshkeep_engine::SharedEngine;

    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("A/a.stl"), 100);
    touch(&lib.path().join("B/b.stl"), 100);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Watch).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let listed = |engine: &Engine| engine.list_projects(&ListQuery::default()).unwrap();
    let status = |engine: &mut Engine| engine.roots().unwrap()[0].clone();

    // the drive drops out after the walk has read a part of it
    let job = engine.scan_job(&root.id, "startup").unwrap();
    fs::remove_dir_all(lib.path().join("B")).unwrap();
    let walk = job.walk(|_| {});
    fs::remove_dir_all(lib.path()).unwrap();
    assert!(matches!(engine.finish_scan(job, walk), Err(EngineError::RootOffline(_))));
    assert_eq!(listed(&engine).len(), 2, "the partial walk (A only) did not replace the rows");
    assert!(listed(&engine).iter().all(|p| p.offline));

    // it was seen offline during the walk and is back, empty, when the walk ends: the walk
    // is not trusted, and an empty folder where projects are known is not "all deleted"
    fs::create_dir_all(lib.path()).unwrap();
    touch(&lib.path().join("A/a.stl"), 100);
    assert_eq!(status(&mut engine).status, RootStatus::Online);
    let job = engine.scan_job(&root.id, "startup").unwrap();
    let walk = job.walk(|_| {});
    fs::remove_dir_all(lib.path()).unwrap();
    assert_eq!(status(&mut engine).status, RootStatus::Offline);
    fs::create_dir_all(lib.path()).unwrap();
    assert!(engine.scan_overtaken(&job));
    assert!(matches!(engine.finish_scan(job, walk), Err(EngineError::RootOffline(_))));
    assert_eq!(listed(&engine).len(), 2);

    // a mount point without its share: the folder exists and is empty
    let shared = SharedEngine::new(engine);
    for trigger in ["startup", "resync", "catchup", "watch", "poll", "import"] {
        assert!(
            matches!(shared.scan_root(&root.id, trigger, |_| {}), Err(EngineError::RootOffline(_))),
            "{trigger}"
        );
    }
    let mut engine = shared.lock().unwrap();
    // the poll timer's own entry point is such a scan too, and says so in the status
    assert!(matches!(engine.poll_root(&root.id), Err(EngineError::RootOffline(_))));
    assert_eq!(listed(&engine).len(), 2, "kept");
    assert!(listed(&engine).iter().all(|p| p.offline));
    let problem = status(&mut engine).last_error.unwrap_or_default();
    assert!(problem.contains("folder is empty"), "{problem}");
    assert_eq!(status(&mut engine).last_error_kind, Some(RootProblem::Empty));
    // The roots read the window does after every scan finds a folder it can list. That is
    // not the library being back: the root stays offline, and so do its projects.
    assert_eq!(status(&mut engine).status, RootStatus::Offline);
    assert!(listed(&engine).iter().all(|p| p.offline));

    // the user's own rescan is the confirmation that the projects are gone
    assert_eq!(engine.scan_root(&root.id, |_| {}).unwrap().projects, 0);
    assert!(listed(&engine).is_empty());
    assert_eq!(status(&mut engine).last_scan.unwrap().trigger, "manual");
    // with the folder filled again, a poll is an ordinary scan
    touch(&lib.path().join("A/a.stl"), 100);
    assert_eq!(engine.poll_root(&root.id).unwrap().projects, 1);
    assert_eq!(status(&mut engine).last_scan.unwrap().trigger, "poll");
}

/// An entry that was taken out of a packed project's archive: the archive is there, so only
/// the read finds out. The root is reachable, and a scan lists the archive again.
#[test]
fn an_entry_gone_from_a_packed_archive_is_dropped_by_the_next_scan() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    fs::create_dir_all(lib.path().join("Clip")).unwrap();
    fs::write(lib.path().join("Clip/project.yaml"), "packed: Clip.zip\n").unwrap();
    let zip = lib.path().join("Clip/Clip.zip");
    write_zip(&zip, &[("a.stl", b"solid a"), ("b.stl", b"solid b, a bit longer")]);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = engine.list_projects(&ListQuery::default()).unwrap()[0].id.clone();
    assert!(
        engine.has_file(&id, "Clip.zip/b.stl"),
        "{:?}",
        engine.get_project(&id).unwrap().files
    );
    assert_eq!(
        engine.locate(&id, "Clip.zip/b.stl").unwrap().read().unwrap(),
        b"solid b, a bit longer"
    );

    write_zip(&zip, &[("a.stl", b"solid a")]);
    let read = engine.locate(&id, "Clip.zip/b.stl").unwrap().read();
    assert!(
        matches!(&read, Err(EngineError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound),
        "{read:?}"
    );
    assert_eq!(engine.stale_root(&id, Some("Clip.zip/b.stl")), None, "the archive itself is there");
    assert_eq!(engine.online_root_of(&id), Some(root.id.clone()));
    assert!(engine.has_file(&id, "Clip.zip/b.stl"), "still listed until the root is read again");

    engine.scan_root_as(&root.id, "resync", |_| {}).unwrap();
    assert!(!engine.has_file(&id, "Clip.zip/b.stl"));
    assert!(engine.has_file(&id, "Clip.zip/a.stl"));
    assert_eq!(engine.online_root_of("no-such-project"), None);
}

// ---- codebase review 2026-11-20, data loss and crashes (#114 to #121) ---------------------

/// Takes away the right to list a folder until it is dropped: what a share that dropped or
/// a folder of another account looks like to a scan.
///
/// Where that does not bind the account the tests run as (root in a container), the tests
/// that need it have nothing to check. They fail then instead of passing without a look,
/// unless `MESHKEEP_SKIP_PERMISSION_TESTS` is set: a run that says so gets `None`.
struct Unlistable(std::path::PathBuf);

impl Unlistable {
    fn new(dir: &Path) -> Option<Unlistable> {
        let guard = Unlistable(dir.to_path_buf());
        guard.set(true);
        if fs::read_dir(dir).is_ok() {
            assert!(
                std::env::var_os("MESHKEEP_SKIP_PERMISSION_TESTS").is_some(),
                "{} can still be listed after its permissions were taken away, so this test cannot check anything; \
                 set MESHKEEP_SKIP_PERMISSION_TESTS=1 to skip it where permissions do not bind the account (root)",
                dir.display()
            );
            eprintln!("skipped: {} can still be listed by this account", dir.display());
            return None;
        }
        Some(guard)
    }

    #[cfg(unix)]
    fn set(&self, deny: bool) {
        use std::os::unix::fs::PermissionsExt;
        let mode = if deny { 0o000 } else { 0o755 };
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(mode));
    }

    #[cfg(windows)]
    fn set(&self, deny: bool) {
        // "Everyone" by its SID, so the language of the system does not matter
        let mut cmd = std::process::Command::new("icacls");
        cmd.arg(&self.0);
        if deny {
            cmd.args(["/deny", "*S-1-1-0:(RD)"]);
        } else {
            cmd.args(["/remove:d", "*S-1-1-0"]);
        }
        let _ = cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    }
}

impl Drop for Unlistable {
    fn drop(&mut self) {
        self.set(false);
    }
}

fn rel_paths(engine: &Engine) -> Vec<String> {
    let mut rels: Vec<String> = engine
        .list_projects(&ListQuery::default())
        .unwrap()
        .into_iter()
        .map(|p| p.rel_path)
        .collect();
    rels.sort();
    rels
}

/// #115, rule 3: a root that is there but cannot be listed is offline, not empty.
#[test]
fn a_root_that_cannot_be_listed_is_offline_and_keeps_its_projects() {
    use meshkeep_engine::model::RootStatus;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("A/a.stl"), 10);
    touch(&lib.path().join("B/b.stl"), 10);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(rel_paths(&engine), vec!["A", "B"]);

    let Some(locked) = Unlistable::new(lib.path()) else { return };
    // a manual scan, the one that may take an empty folder at its word
    let scan = engine.scan_root(&root.id, |_| {});
    assert!(matches!(scan, Err(EngineError::RootOffline(_))), "{scan:?}");
    assert_eq!(rel_paths(&engine), vec!["A", "B"], "the projects stay");
    assert!(engine.list_projects(&ListQuery::default()).unwrap().iter().all(|p| p.offline));
    assert_eq!(engine.root(&root.id).unwrap().status, RootStatus::Offline);
    // the roots read the window does after every scan looks at the folder again: a folder
    // that is there but still cannot be listed stays offline, and so do its projects
    assert_eq!(engine.roots().unwrap()[0].status, RootStatus::Offline);
    assert!(engine.list_projects(&ListQuery::default()).unwrap().iter().all(|p| p.offline));

    drop(locked);
    assert_eq!(engine.roots().unwrap()[0].status, RootStatus::Online, "listable again");
    assert_eq!(engine.scan_root(&root.id, |_| {}).unwrap().projects, 2);
    assert_eq!(engine.root(&root.id).unwrap().status, RootStatus::Online);
    assert!(engine.list_projects(&ListQuery::default()).unwrap().iter().all(|p| !p.offline));
}

/// #115: what lies below a folder the scan could not list was not seen, which is not the
/// same as deleted. Everything the scan did see is still replaced.
#[test]
fn projects_below_a_folder_that_cannot_be_listed_stay_in_the_index() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Open/a.stl"), 10);
    touch(&lib.path().join("Locked/Deep/b.stl"), 10);
    touch(&lib.path().join("Locked/Other/c.stl"), 10);
    touch(&lib.path().join("Solo/d.stl"), 10);
    touch(&lib.path().join("Gone/e.stl"), 10);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(rel_paths(&engine), vec!["Gone", "Locked/Deep", "Locked/Other", "Open", "Solo"]);

    fs::remove_dir_all(lib.path().join("Gone")).unwrap();
    touch(&lib.path().join("New/f.stl"), 10);
    // a folder above projects, and a folder that is a project itself
    let Some(above) = Unlistable::new(&lib.path().join("Locked")) else {
        return;
    };
    let Some(project) = Unlistable::new(&lib.path().join("Solo")) else {
        return;
    };
    let report = engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(report.projects, 2, "what the scan could read: New and Open");
    assert_eq!(
        rel_paths(&engine),
        vec!["Locked/Deep", "Locked/Other", "New", "Open", "Solo"],
        "Gone is gone, the unread ones are kept: {:?}",
        report.warnings
    );
    assert!(
        report.warnings.iter().any(|w| w.contains("3 project(s) kept")),
        "{:?}",
        report.warnings
    );

    // readable again: the next scan is the whole truth
    drop(above);
    drop(project);
    fs::remove_dir_all(lib.path().join("Locked/Other")).unwrap();
    assert_eq!(engine.scan_root(&root.id, |_| {}).unwrap().projects, 4);
    assert_eq!(rel_paths(&engine), vec!["Locked/Deep", "New", "Open", "Solo"]);
}

/// #114: the printing notes reach the form, and a save that names one field leaves the
/// others as the file has them.
#[test]
fn printing_notes_are_read_and_an_edit_of_one_field_keeps_the_rest() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Vase/vase.stl"), 10);
    let yaml = lib.path().join("Vase/project.yaml");
    fs::write(&yaml, "metadata:\n  title: Vase\nprinting:\n  notes: 0.2 mm, vase mode\n").unwrap();
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = engine.list_projects(&ListQuery::default()).unwrap()[0].id.clone();

    let read = engine.get_project(&id).unwrap();
    assert_eq!(read.notes.as_deref(), Some("0.2 mm, vase mode"));
    assert_eq!(read.supports_required, None);

    let saved = engine
        .update_metadata(
            &id,
            UpdateMetadata {
                title: Some("Spiral Vase".into()),
                expected_stamp: read.sidecar_stamp,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(saved.title, "Spiral Vase");
    assert_eq!(
        saved.notes.as_deref(),
        Some("0.2 mm, vase mode"),
        "what a save returns carries the notes too"
    );
    assert_eq!(saved.supports_required, None);
    let text = fs::read_to_string(&yaml).unwrap();
    assert!(text.contains("notes: 0.2 mm, vase mode"), "{text}");
    assert!(!text.contains("supports_required"), "{text}");
}

/// Rewrites the compression method of one entry, in its local header and in the archive's
/// directory, to bzip2 (12): a method this build has no decoder for, as 7-Zip writes it.
fn mark_bzip2(zip_path: &Path, entry: &str) {
    let mut bytes = fs::read(zip_path).unwrap();
    let mut patched = 0;
    for (signature, method_at, name_len_at, name_at) in [(&b"PK\x03\x04"[..], 8, 26, 30), (&b"PK\x01\x02"[..], 10, 28, 46)] {
        let mut i = 0;
        while i + name_at <= bytes.len() {
            if &bytes[i..i + 4] == signature {
                let len = u16::from_le_bytes([bytes[i + name_len_at], bytes[i + name_len_at + 1]]) as usize;
                if bytes.get(i + name_at..i + name_at + len) == Some(entry.as_bytes()) {
                    bytes[i + method_at..i + method_at + 2].copy_from_slice(&12u16.to_le_bytes());
                    patched += 1;
                }
            }
            i += 1;
        }
    }
    assert_eq!(patched, 2, "local header and directory entry of {entry}");
    fs::write(zip_path, bytes).unwrap();
}

/// #118: an entry the zip reader cannot decode is listed with a warning, and unpacking
/// keeps the archive: it is the only copy of that file.
#[test]
fn a_packed_entry_that_cannot_be_decoded_is_listed_and_unpacking_keeps_the_archive() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let zip = lib.path().join("Clip/Clip.zip");
    write_zip(&zip, &[("a.stl", b"solid a"), ("b.stl", b"solid b, a bit longer")]);
    mark_bzip2(&zip, "b.stl");
    fs::write(lib.path().join("Clip/project.yaml"), "packed: Clip.zip\n").unwrap();

    let mut engine = Engine::open(data.path()).unwrap();
    let removed = std::sync::Arc::new(AtomicU32::new(0));
    let counter = removed.clone();
    engine.set_deleter(std::sync::Arc::new(move |p: &Path| {
        counter.fetch_add(1, Ordering::SeqCst);
        fs::remove_file(p)
    }));
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = engine.list_projects(&ListQuery::default()).unwrap()[0].id.clone();
    let listed = |engine: &Engine| {
        let p = engine.get_project(&id).unwrap();
        assert!(engine.has_file(&id, "Clip.zip/a.stl"), "{:?}", p.files);
        assert!(
            engine.has_file(&id, "Clip.zip/b.stl"),
            "listed although it cannot be read: {:?}",
            p.files
        );
        let notes: Vec<&String> = p.warnings.iter().filter(|w| w.contains("cannot be read")).collect();
        assert_eq!(notes.len(), 1, "{:?}", p.warnings);
        assert!(notes[0].contains("b.stl"), "{:?}", p.warnings);
    };
    listed(&engine);
    // the preview comes from a model that can be read, not from the largest one
    let preview_from = |engine: &Engine| {
        let job = engine.thumb_queue(10).unwrap().into_iter().find(|j| j.project_id == id);
        job.map(|j| j.rel_path)
    };
    assert_eq!(preview_from(&engine).as_deref(), Some("Clip.zip/a.stl"));
    // the second scan takes the listing from the index; the warning comes with it
    engine.scan_root(&root.id, |_| {}).unwrap();
    listed(&engine);
    assert_eq!(preview_from(&engine).as_deref(), Some("Clip.zip/a.stl"));
    assert_eq!(engine.locate(&id, "Clip.zip/a.stl").unwrap().read().unwrap(), b"solid a");
    assert!(engine.locate(&id, "Clip.zip/b.stl").unwrap().read().is_err());

    // "unpack" without `keep_archive`: the archive would go to the trash
    let (unpacked, notes) = engine.unpack_project(&id, false, &mut |_| {}).unwrap();
    assert_eq!(removed.load(Ordering::SeqCst), 0, "nothing was removed");
    assert!(zip.is_file(), "the archive stays");
    assert_eq!(fs::read(lib.path().join("Clip/a.stl")).unwrap(), b"solid a");
    assert!(!lib.path().join("Clip/b.stl").exists());
    assert_eq!(unpacked.packed, None);
    assert!(
        notes.iter().any(|n| n.contains("b.stl") && n.contains("archive was kept")),
        "{notes:?}"
    );
}

/// #121: the app's own folders are no place for a project, and a file moved into a folder
/// above projects would turn that folder into one project that swallows them.
#[test]
fn moves_and_renames_refuse_reserved_folders_and_folders_above_projects() {
    use meshkeep_engine::MoveFilesDest;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Gridfinity/Bins/bin.stl"), 10);
    touch(&lib.path().join("Gridfinity/Lids/lid.stl"), 10);
    touch(&lib.path().join("Parts/_Originals/part.stl"), 10);
    touch(&lib.path().join("Loose/x.stl"), 10);
    touch(&lib.path().join("Loose/y.stl"), 10);
    let mut engine = Engine::open(data.path()).unwrap();
    plain_deleter(&mut engine);
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let before = rel_paths(&engine);
    assert_eq!(before, vec!["Gridfinity/Bins", "Gridfinity/Lids", "Loose", "Parts/_Originals"]);
    let id = |rel: &str| format!("{}:{rel}", root.id);

    // move_projects: a destination in one of the app's folders, in any spelling
    for dest in [
        "_Originals",
        "_originals",
        "_Originals/2026",
        ".meshkeep-import",
        "_Inbox",
        "Decor/.meshkeep",
    ] {
        let moved = engine.move_projects(&[id("Loose")], &root.id, dest);
        assert!(matches!(moved, Err(EngineError::NotAllowed(_))), "{dest}: {moved:?}");
    }
    // ... and a project that is called like one of them cannot land directly below the root
    let report = engine.move_projects(&[id("Parts/_Originals")], &root.id, "").unwrap();
    assert!(report.moved.is_empty());
    assert!(report.failed[0].message.contains("reserved"), "{:?}", report.failed);

    // rename_project: directly below the root the names are taken, further down they are not
    for name in ["_Originals", "_ORIGINALS", ".meshkeep-import", "_Inbox"] {
        let renamed = engine.rename_project(&id("Loose"), name);
        assert!(matches!(renamed, Err(EngineError::NotAllowed(_))), "{name}: {renamed:?}");
    }
    assert!(lib.path().join("Loose/x.stl").is_file());

    // move_files: a folder that holds projects is neither a project nor a new folder
    let dest = |rel: &str| MoveFilesDest {
        root_id: root.id.clone(),
        rel: rel.to_string(),
    };
    let above = engine.move_files(&id("Loose"), &["x.stl".to_string()], &dest("Gridfinity"));
    assert!(
        matches!(&above, Err(EngineError::NotAllowed(m)) if m.contains("holds other projects")),
        "{above:?}"
    );
    let reserved = engine.move_files(&id("Loose"), &["x.stl".to_string()], &dest("_Originals"));
    assert!(matches!(reserved, Err(EngineError::NotAllowed(_))), "{reserved:?}");
    // where upper and lower case are one name (Windows, macOS), `gridfinity` is that folder
    if lib.path().join("gridfinity").is_dir() {
        let other_case = engine.move_files(&id("Loose"), &["x.stl".to_string()], &dest("gridfinity"));
        assert!(
            matches!(&other_case, Err(EngineError::NotAllowed(m)) if m.contains("holds other projects")),
            "{other_case:?}"
        );
        let inside = engine.move_files(&id("Loose"), &["x.stl".to_string()], &dest("GRIDFINITY/bins/sub"));
        assert!(
            matches!(&inside, Err(EngineError::NotAllowed(m)) if m.contains("inside another project")),
            "{inside:?}"
        );
        let same = engine.move_files(&id("Loose"), &["x.stl".to_string()], &dest("loose"));
        assert!(
            matches!(&same, Err(EngineError::NotAllowed(m)) if m.contains("already")),
            "{same:?}"
        );
    }
    assert!(lib.path().join("Loose/x.stl").is_file());
    assert!(!lib.path().join("Gridfinity/x.stl").exists());

    // nothing moved, and a scan finds what it found before
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(rel_paths(&engine), before);

    // the neighbours of the refused cases still work
    let into_project = engine
        .move_files(&id("Loose"), &["x.stl".to_string()], &dest("Gridfinity/Bins"))
        .unwrap();
    assert!(into_project.failed.is_empty(), "{:?}", into_project.failed);
    assert!(lib.path().join("Gridfinity/Bins/x.stl").is_file());
    let deeper = engine.rename_project(&id("Gridfinity/Lids"), "_Originals").unwrap();
    assert_eq!(deeper.rel_path, "Gridfinity/_Originals");
}

// ---- review of the fixes above: what a scan read in part ------------------------------------

/// #115: a project the scan found but could not read all of keeps the file rows below the
/// folder it could not list, and a download bundle whose `files/` could not be listed is
/// still the project it was, not gone and not split into the folders next to `files/`.
#[test]
fn a_project_read_in_part_keeps_what_the_index_knows_of_the_rest() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Kit/base.stl"), 10);
    touch(&lib.path().join("Kit/models/a.stl"), 20);
    touch(&lib.path().join("Kit/models/b.stl"), 30);
    // a bundle of nothing but `files/`, and one with a picture and a folder of extras
    touch(&lib.path().join("Bundle/files/model.stl"), 10);
    touch(&lib.path().join("Wrap/cover.jpg"), 10);
    touch(&lib.path().join("Wrap/files/w.stl"), 10);
    touch(&lib.path().join("Wrap/extra/e.stl"), 10);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(rel_paths(&engine), vec!["Bundle", "Kit", "Wrap"]);
    let id = |rel: &str| format!("{}:{rel}", root.id);
    let files = |engine: &Engine, rel: &str| -> Vec<String> {
        engine
            .get_project(&id(rel))
            .unwrap()
            .files
            .into_iter()
            .map(|f| f.rel_path)
            .collect()
    };
    assert_eq!(files(&engine, "Kit"), vec!["base.stl", "models/a.stl", "models/b.stl"]);
    assert_eq!(files(&engine, "Wrap"), vec!["cover.jpg", "extra/e.stl", "files/w.stl"]);

    touch(&lib.path().join("Kit/new.stl"), 5);
    let Some(models) = Unlistable::new(&lib.path().join("Kit/models")) else {
        return;
    };
    let Some(bundle) = Unlistable::new(&lib.path().join("Bundle/files")) else {
        return;
    };
    let Some(wrap) = Unlistable::new(&lib.path().join("Wrap/files")) else {
        return;
    };
    let report = engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(rel_paths(&engine), vec!["Bundle", "Kit", "Wrap"], "{:?}", report.warnings);
    // The report is about what the scan wrote: Kit with its two readable files and the two
    // carried over. `Wrap/extra` was found and left out, and its file is not counted.
    assert_eq!((report.projects, report.files), (1, 4), "{:?}", report.warnings);
    // Kit: what could be read is read again, what could not is as it was
    let kit = engine.get_project(&id("Kit")).unwrap();
    assert_eq!(files(&engine, "Kit"), vec!["base.stl", "models/a.stl", "models/b.stl", "new.stl"]);
    assert_eq!(kit.model_count, 4);
    assert_eq!(kit.total_bytes, 65);
    assert!(
        kit.warnings.iter().any(|w| w.contains("2 file(s) could not be read")),
        "{:?}",
        kit.warnings
    );
    // the bundles: still the projects they were, with the files they had
    assert_eq!(files(&engine, "Bundle"), vec!["files/model.stl"]);
    assert_eq!(files(&engine, "Wrap"), vec!["cover.jpg", "extra/e.stl", "files/w.stl"]);
    // an edit reads the one project again, and reads it the same way
    let edited = engine
        .update_metadata(
            &id("Kit"),
            UpdateMetadata {
                title: Some("Kit, renamed".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(edited.title, "Kit, renamed");
    assert_eq!(edited.files.len(), 4, "{:?}", edited.files);

    // readable again: the next scan is the whole truth
    drop(models);
    drop(bundle);
    drop(wrap);
    fs::remove_file(lib.path().join("Kit/models/b.stl")).unwrap();
    fs::remove_dir_all(lib.path().join("Wrap/files")).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(rel_paths(&engine), vec!["Bundle", "Kit", "Wrap/extra"]);
    assert_eq!(files(&engine, "Kit"), vec!["base.stl", "models/a.stl", "new.stl"]);
    let kit = engine.get_project(&id("Kit")).unwrap();
    assert_eq!(kit.title, "Kit, renamed");
    assert!(kit.warnings.is_empty(), "{:?}", kit.warnings);
}

/// #116: a `project.yaml` that is there but cannot be opened does not reset the project to
/// a folder name without tags. The index shows what it read last, and says so.
#[test]
fn a_sidecar_that_cannot_be_opened_keeps_the_metadata_read_last() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Vase/vase.stl"), 10);
    touch(&lib.path().join("Fresh/fresh.stl"), 10);
    let yaml = lib.path().join("Vase/project.yaml");
    fs::write(&yaml, "metadata:\n  title: Spiral Vase\n  creator: Ada\n  tags: [decor, vase]\n").unwrap();
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = |rel: &str| format!("{}:{rel}", root.id);
    assert_eq!(engine.get_project(&id("Vase")).unwrap().title, "Spiral Vase");

    // a folder of that name: it is there, and reading it as a file fails on every system
    fs::remove_file(&yaml).unwrap();
    fs::create_dir(&yaml).unwrap();
    fs::create_dir(lib.path().join("Fresh/project.yaml")).unwrap();
    touch(&lib.path().join("Vase/lid.stl"), 10);
    let report = engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(report.projects, 2, "{:?}", report.warnings);
    let vase = engine.get_project(&id("Vase")).unwrap();
    assert_eq!(vase.title, "Spiral Vase");
    assert_eq!(vase.creator.as_deref(), Some("Ada"));
    assert_eq!(vase.tags, vec!["decor", "vase"]);
    assert_eq!(vase.model_count, 2, "the files are read as they are now");
    assert!(matches!(vase.sidecar, SidecarState::Malformed(_)), "{:?}", vase.sidecar);
    assert!(vase.warnings.iter().any(|w| w.contains("read last")), "{:?}", vase.warnings);
    let found = engine
        .list_projects(&ListQuery {
            text: Some("decor".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(found.len(), 1, "still found by its tag");
    // a project the index never read a sidecar of has nothing to keep
    let fresh = engine.get_project(&id("Fresh")).unwrap();
    assert_eq!(fresh.title, "Fresh");
    assert!(matches!(fresh.sidecar, SidecarState::Malformed(_)));

    // the file is back: its content counts again
    fs::remove_dir(&yaml).unwrap();
    fs::write(&yaml, "metadata:\n  title: Vase, second edition\n").unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let vase = engine.get_project(&id("Vase")).unwrap();
    assert_eq!(vase.title, "Vase, second edition");
    assert!(vase.tags.is_empty());
    assert!(matches!(vase.sidecar, SidecarState::Ok));
}

/// #118: an archive none of whose files can be decoded stays packed. Unpacking it would
/// write nothing and take the files out of the listing.
#[test]
fn unpacking_an_archive_with_nothing_readable_in_it_is_refused() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let zip = lib.path().join("Clip/Clip.zip");
    write_zip(&zip, &[("a.stl", b"solid a, long enough"), ("b.stl", b"solid b, a bit longer")]);
    mark_bzip2(&zip, "a.stl");
    mark_bzip2(&zip, "b.stl");
    let yaml = lib.path().join("Clip/project.yaml");
    fs::write(&yaml, "packed: Clip.zip\n").unwrap();
    let mut engine = Engine::open(data.path()).unwrap();
    plain_deleter(&mut engine);
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = engine.list_projects(&ListQuery::default()).unwrap()[0].id.clone();

    for keep_archive in [false, true] {
        let unpacked = engine.unpack_project(&id, keep_archive, &mut |_| {});
        assert!(
            matches!(&unpacked, Err(EngineError::NotAllowed(m)) if m.contains("none of its 2 file(s)")),
            "{unpacked:?}"
        );
    }
    assert!(zip.is_file());
    assert_eq!(fs::read_to_string(&yaml).unwrap(), "packed: Clip.zip\n", "still packed");
    assert_eq!(fs::read_dir(lib.path().join("Clip")).unwrap().count(), 2, "nothing was written");
    let p = engine.get_project(&id).unwrap();
    assert_eq!(p.packed.as_deref(), Some("Clip.zip"));
    assert!(
        engine.has_file(&id, "Clip.zip/a.stl") && engine.has_file(&id, "Clip.zip/b.stl"),
        "{:?}",
        p.files
    );
}

// ---- second review of the branch -----------------------------------------------------------

/// #118: a zip stays packed only when the app can read at least one of its models. One it
/// can read none of would be a project that shows no model, gets no preview and cannot be
/// unpacked either.
#[test]
fn a_packed_import_needs_a_model_the_app_can_read() {
    use meshkeep_engine::import::{ArchivePolicy, ImportAction, ImportRequest, ImportRequestItem};
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let downloads = tempfile::tempdir().unwrap();
    let sealed = downloads.path().join("Sealed.zip");
    write_zip(
        &sealed,
        &[
            ("a.stl", b"solid a, long enough"),
            ("b.stl", b"solid b, a bit longer"),
            ("readme.txt", b"hello"),
        ],
    );
    mark_bzip2(&sealed, "a.stl");
    mark_bzip2(&sealed, "b.stl");
    let mixed = downloads.path().join("Mixed.zip");
    write_zip(&mixed, &[("a.stl", b"solid a, long enough"), ("b.stl", b"solid b, a bit longer")]);
    mark_bzip2(&mixed, "b.stl");

    let mut engine = Engine::open(data.path()).unwrap();
    plain_deleter(&mut engine);
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    let request = |source: &Path, name: &str| ImportRequest {
        root_id: root.id.clone(),
        archive_policy: ArchivePolicy::Trash,
        apply_hints: false,
        fetch_pages: false,
        items: vec![ImportRequestItem {
            source: source.to_path_buf(),
            action: ImportAction::Packed,
            name: name.to_string(),
        }],
    };

    let report = engine.execute_import(&request(&sealed, "Sealed"), |_| {}).unwrap();
    assert!(report.projects.is_empty(), "{:?}", report.projects);
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert!(
        report.errors[0].contains("none of the archive's 2 model file(s) can be read here"),
        "{:?}",
        report.errors
    );
    assert!(sealed.is_file(), "a refused archive stays where it was");
    assert!(!lib.path().join("Sealed").exists());
    assert!(!lib.path().join(".meshkeep-import").exists());

    // one model that can be read is enough; the other is listed with its warning
    let report = engine.execute_import(&request(&mixed, "Mixed"), |_| {}).unwrap();
    assert_eq!(report.errors, Vec::<String>::new());
    assert_eq!(report.projects, vec!["Mixed"]);
    let id = format!("{}:Mixed", root.id);
    assert!(engine.has_file(&id, "Mixed.zip/a.stl") && engine.has_file(&id, "Mixed.zip/b.stl"));
}

/// #115: a row is kept when its folder could not be read, but not below a project the same
/// scan found. A model put next to two projects makes their folder one project; the row of
/// the one that cannot be listed just then is not a second project inside it.
#[test]
fn a_row_below_a_project_the_scan_found_is_not_kept() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Sets/A/a.stl"), 10);
    touch(&lib.path().join("Sets/B/b.stl"), 10);
    touch(&lib.path().join("Other/Deep/o.stl"), 10);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(rel_paths(&engine), vec!["Other/Deep", "Sets/A", "Sets/B"]);

    touch(&lib.path().join("Sets/plate.stl"), 10);
    let Some(a) = Unlistable::new(&lib.path().join("Sets/A")) else {
        return;
    };
    let Some(other) = Unlistable::new(&lib.path().join("Other")) else {
        return;
    };
    let report = engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(
        rel_paths(&engine),
        vec!["Other/Deep", "Sets"],
        "Sets is one project now; the row below a folder nothing was found in stays: {:?}",
        report.warnings
    );
    let sets = engine.get_project(&format!("{}:Sets", root.id)).unwrap();
    let files: Vec<&str> = sets.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(files, vec!["B/b.stl", "plate.stl"]);

    drop(a);
    drop(other);
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(rel_paths(&engine), vec!["Other/Deep", "Sets"]);
    let sets = engine.get_project(&format!("{}:Sets", root.id)).unwrap();
    assert_eq!(sets.files.len(), 3, "{:?}", sets.files);
}

/// Rule 3: a project whose boundary cannot be told after a file left it is still the project
/// the index has. Deleting or moving its last readable model must not drop it together with
/// its favorite because `files/` could not be listed just then.
#[test]
fn a_project_whose_boundary_cannot_be_told_stays_after_a_file_left_it() {
    use meshkeep_engine::MoveFilesDest;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    for kit in ["KitA", "KitB"] {
        touch(&lib.path().join(kit).join("base.stl"), 10);
        touch(&lib.path().join(kit).join("files/part.stl"), 20);
    }
    touch(&lib.path().join("Other/o.stl"), 10);
    let mut engine = Engine::open(data.path()).unwrap();
    plain_deleter(&mut engine);
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = |rel: &str| format!("{}:{rel}", root.id);
    engine.set_favorite(&id("KitA"), true).unwrap();
    engine.set_favorite(&id("KitB"), true).unwrap();

    let Some(a) = Unlistable::new(&lib.path().join("KitA/files")) else {
        return;
    };
    let Some(b) = Unlistable::new(&lib.path().join("KitB/files")) else {
        return;
    };
    // delete_file: the model next to `files/` goes, what `files/` holds is as it was seen last
    let kept = engine.delete_file(&id("KitA"), "base.stl").unwrap();
    let kept = kept.expect("KitA is still a project");
    let files: Vec<&str> = kept.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(files, vec!["files/part.stl"]);
    assert!(!lib.path().join("KitA/base.stl").exists());
    // move_files: the same for the project the file was taken from
    let dest = MoveFilesDest {
        root_id: root.id.clone(),
        rel: "Other".to_string(),
    };
    let report = engine.move_files(&id("KitB"), &["base.stl".to_string()], &dest).unwrap();
    assert_eq!(report.moved, vec!["base.stl"], "{:?}", report.failed);
    let source = report.source.expect("KitB is still a project");
    assert_eq!(source.files.len(), 1, "{:?}", source.files);
    assert!(lib.path().join("Other/base.stl").is_file());

    assert_eq!(rel_paths(&engine), vec!["KitA", "KitB", "Other"]);
    for kit in ["KitA", "KitB"] {
        assert!(engine.get_project(&id(kit)).unwrap().favorite, "{kit} keeps its favorite");
    }

    // readable again: both are the bundles their `files/` makes them
    drop(a);
    drop(b);
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(rel_paths(&engine), vec!["KitA", "KitB", "Other"]);
    assert!(engine.get_project(&id("KitA")).unwrap().warnings.is_empty());
}

/// #121: where upper and lower case are one name to the file system, a destination spelled
/// in another case is the folder that is there. `move_projects` has to know that before it
/// decides the destination is no project.
#[test]
fn move_projects_takes_a_destination_in_another_case_for_the_folder_it_is() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Gridfinity/Bins/bin.stl"), 10);
    touch(&lib.path().join("Loose/x.stl"), 10);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = |rel: &str| format!("{}:{rel}", root.id);
    if !lib.path().join("gridfinity").is_dir() {
        return; // a file system that tells the two apart: `gridfinity` is a new folder there
    }

    let inside = engine.move_projects(&[id("Loose")], &root.id, "gridfinity/bins");
    assert!(
        matches!(&inside, Err(EngineError::NotAllowed(m)) if m.contains("cannot contain other projects")),
        "{:?}",
        inside.map(|r| r.failed)
    );
    assert!(lib.path().join("Loose/x.stl").is_file());

    let report = engine.move_projects(&[id("Loose")], &root.id, "gridfinity").unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(report.moved[0].rel_path, "Gridfinity/Loose", "spelled as the folder is");
    // the same place in yet another spelling: nothing to move
    let again = engine.move_projects(&[id("Gridfinity/Loose")], &root.id, "GRIDFINITY").unwrap();
    assert_eq!(again.moved[0].rel_path, "Gridfinity/Loose");

    let before = rel_paths(&engine);
    assert_eq!(before, vec!["Gridfinity/Bins", "Gridfinity/Loose"]);
    engine.scan_root(&root.id, |_| {}).unwrap();
    assert_eq!(rel_paths(&engine), before, "a scan finds them under the same ids");
}

/// LIB-4: `poll_due` passes over a root that is offline. The poll timer asks the folders of
/// such roots again and tells the engine which ones answer; a root that is back is online and
/// due, one over an empty folder where projects are known stays offline.
#[test]
fn a_polled_root_that_was_offline_is_polled_again_once_its_folder_answers() {
    use meshkeep_engine::model::RootStatus;
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    let share = lib.path().join("share");
    touch(&share.join("A/a.stl"), 10);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(&share, SyncMode::Poll).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let later = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
    assert_eq!(engine.poll_due(later), vec![root.id.clone()]);
    assert!(engine.offline_polled_roots().is_empty());

    fs::remove_dir_all(&share).unwrap();
    assert!(matches!(engine.poll_root(&root.id), Err(EngineError::RootOffline(_))));
    assert!(engine.poll_due(later).is_empty(), "an offline root is not due");
    let away: Vec<String> = engine.offline_polled_roots().into_iter().map(|(id, _)| id).collect();
    assert_eq!(away, vec![root.id.clone()]);
    // still away
    assert!(engine.recheck_offline_polled(&away).unwrap().is_empty());
    assert_eq!(engine.root(&root.id).unwrap().status, RootStatus::Offline);
    // the folder is there again, but empty where a project is known: not the library being back
    fs::create_dir_all(&share).unwrap();
    assert!(engine.recheck_offline_polled(&away).unwrap().is_empty());
    assert_eq!(engine.root(&root.id).unwrap().status, RootStatus::Offline);
    assert!(engine.list_projects(&ListQuery::default()).unwrap().iter().all(|p| p.offline));

    // back with what it held
    touch(&share.join("A/a.stl"), 10);
    assert!(
        engine.recheck_offline_polled(&["no-such-root".to_string()]).unwrap().is_empty(),
        "only the roots that were asked about"
    );
    assert_eq!(engine.recheck_offline_polled(&away).unwrap(), away);
    assert_eq!(engine.root(&root.id).unwrap().status, RootStatus::Online);
    assert!(engine.list_projects(&ListQuery::default()).unwrap().iter().all(|p| !p.offline));
    assert!(engine.offline_polled_roots().is_empty());
    assert_eq!(engine.poll_due(later), vec![root.id.clone()], "due again");
    assert_eq!(engine.poll_root(&root.id).unwrap().projects, 1);
}

/// A file the app itself has just taken out of a project is gone, also when the folder cannot
/// be read right after: the project stays with what it had, but not with that file listed
/// "as seen last".
#[test]
fn a_file_the_app_deleted_is_not_carried_over_when_the_folder_cannot_be_read_after() {
    use std::sync::{Arc, Mutex};
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Kit/a.stl"), 10);
    touch(&lib.path().join("Kit/b.stl"), 20);
    let mut engine = Engine::open(data.path()).unwrap();
    // the folder drops out of reach the moment the file has gone
    let locked: Arc<Mutex<Option<Unlistable>>> = Arc::new(Mutex::new(None));
    let slot = locked.clone();
    engine.set_deleter(Arc::new(move |p: &Path| {
        fs::remove_file(p)?;
        *slot.lock().unwrap() = Unlistable::new(p.parent().unwrap());
        Ok(())
    }));
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = format!("{}:Kit", root.id);

    let kept = engine.delete_file(&id, "a.stl").unwrap();
    if locked.lock().unwrap().is_none() {
        return;
    }
    let kept = kept.expect("Kit is still a project");
    let files: Vec<&str> = kept.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(files, vec!["b.stl"], "what could not be read is kept, the deleted file is not");
    assert!(
        kept.warnings.iter().any(|w| w.contains("1 file(s) could not be read")),
        "{:?}",
        kept.warnings
    );

    drop(locked.lock().unwrap().take());
    engine.scan_root(&root.id, |_| {}).unwrap();
    let kit = engine.get_project(&id).unwrap();
    assert_eq!(kit.files.len(), 1);
    assert!(kit.warnings.is_empty(), "{:?}", kit.warnings);
}

/// "Reload" after a save conflict. `get_project` answers from the index and takes the stamp
/// from the file: on a root nothing has scanned since, that is the old metadata under the new
/// stamp, and a save from there passes the stamp check and writes the old values back.
#[test]
fn reload_reads_a_project_from_its_folder_not_from_the_index() {
    let data = tempfile::tempdir().unwrap();
    let lib = tempfile::tempdir().unwrap();
    touch(&lib.path().join("Vase/vase.stl"), 100);
    let mut engine = Engine::open(data.path()).unwrap();
    let root = engine.add_root(lib.path(), SyncMode::Manual).unwrap();
    engine.scan_root(&root.id, |_| {}).unwrap();
    let id = engine.list_projects(&ListQuery::default()).unwrap()[0].id.clone();
    let update = |tags: &[&str]| UpdateMetadata {
        tags: Some(tags.iter().map(|t| t.to_string()).collect()),
        ..Default::default()
    };
    let saved = engine.update_metadata(&id, update(&["one"])).unwrap();

    // another program writes the file; nothing scans
    let yaml = lib.path().join("Vase/project.yaml");
    let text = fs::read_to_string(&yaml).unwrap();
    assert!(text.contains("one"));
    fs::write(&yaml, text.replace("one", "written-outside")).unwrap();

    let indexed = engine.get_project(&id).unwrap();
    assert_eq!(indexed.tags, ["one"], "the index has not seen it");
    assert_ne!(indexed.sidecar_stamp, saved.sidecar_stamp, "while the stamp is the file's");

    let fresh = engine.reload_project(&id).unwrap();
    assert_eq!(fresh.tags, ["written-outside"]);
    assert_eq!(fresh.sidecar_stamp, indexed.sidecar_stamp);
    assert_eq!(engine.get_project(&id).unwrap().tags, ["written-outside"], "and the index follows");

    // a tag added now is added to what is on disk
    let next = UpdateMetadata {
        expected_stamp: fresh.sidecar_stamp,
        ..update(&["written-outside", "mine"])
    };
    engine.update_metadata(&id, next).unwrap();
    let text = fs::read_to_string(&yaml).unwrap();
    assert!(text.contains("written-outside") && text.contains("mine"), "{text}");
}
