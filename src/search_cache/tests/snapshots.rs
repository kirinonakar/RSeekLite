use super::*;
use crate::search_cache::names::{Extensions, file::Data};

#[test]
fn cached_folder_scope_tracks_nested_roots_and_live_moves() {
    let db = Connection::open_in_memory().unwrap();
    index::schema(&db).unwrap();
    let root = add(&db, 0, r"C:\Project", 16);
    let work = add(&db, root, "Work", 16);
    let dev = add(&db, work, "NODE_MODULES", 16);
    let dev_file = add(&db, dev, "dev.txt", 0);
    let moved = add(&db, work, "moved.txt", 0);
    let nested_root = add(&db, 0, r"C:\Project\Work\External", 16);
    let kept = add(&db, nested_root, "kept.txt", 0);
    add(&db, root, "outside.txt", 0);
    index::finish(&db, false).unwrap();
    index::enable_search_changes(&db).unwrap();
    let names = Names::load(&db, 8, &Default::default(), 1024 * 1024).unwrap();
    names.prepare_path_order(&Default::default());
    let base = Base {
        names: Arc::new(names),
        revision: 0,
    };
    let mut options = Options {
        folder: Some(r"c:\project\work".into()),
        exclude_dev: true,
        sort: "path".into(),
        ..Default::default()
    };
    let find = |revision, options: &Options| {
        let view = View::with_changes(&base, &db, revision, None)
            .unwrap()
            .unwrap();
        let query = Names::query("", options).unwrap();
        let mut hits = Vec::new();
        assert!(
            view.stream(&db, &query, options, &Default::default(), 48, None, |id| {
                hits.push(id);
                Ok(())
            })
            .unwrap()
        );
        let plan = search::plan(&db, "", options, None).unwrap();
        let mut expected = Vec::new();
        search::stream(&db, &plan, Default::default(), |id| {
            expected.push(id);
            Ok(())
        })
        .unwrap();
        assert_eq!(hits, expected);
        hits
    };
    assert_eq!(find(0, &options), [nested_root, kept, moved]);

    index::relocate(&db, moved, root, OsStr::new("moved.txt")).unwrap();
    index::relocate(&db, dev, work, OsStr::new("Packages")).unwrap();
    let revision = index::search_revision(&db).unwrap().unwrap();
    assert_eq!(find(revision, &options), [nested_root, kept, dev, dev_file]);
    options.folder = Some(r"C:\Project\Missing".into());
    assert!(find(revision, &options).is_empty());
}

#[test]
fn failed_load_reports_once_then_retries_the_same_revision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.db");
    let db = Connection::open(&path).unwrap();
    index::schema(&db).unwrap();
    index::finish(&db, false).unwrap();
    add(&db, 0, r"C:\", 16);
    index::enable_search_changes(&db).unwrap();
    let cache = Cache::new(path);
    let config = Config::default();
    let mut reports = 0;
    let error = cache
        .load_with_budget(&config, 0, |_, count, _| {
            assert_eq!(count, 1);
            reports += 1;
        })
        .unwrap_err();
    assert!(error.is::<MemoryBudget>());
    assert_eq!(reports, 1);
    cache
        .load(&config, |_, _, _| panic!("duplicate report"))
        .unwrap();
    assert_eq!(cache.publication(), 0);
    cache.state.lock().unwrap().retry_at = Some(Instant::now());
    assert!(cache.retry_due());
    cache
        .load(&config, |_, _, _| panic!("duplicate report"))
        .unwrap();
    assert_eq!(cache.publication(), 1);
    assert!(!cache.retry_due());
}

#[test]
fn persisted_base_is_reused_and_transactions_overlay_only_changed_entries() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("index.db");
    let writer = Connection::open(&path).unwrap();
    index::schema(&writer).unwrap();
    index::finish(&writer, false).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    let root = add(&writer, 0, r"C:\", 16);
    let folder = add(&writer, root, "old-folder", 16);
    let kept = add(&writer, folder, "keep.txt", 0);
    let removed = add(&writer, root, "removed.txt", 0);
    index::enable_search_changes(&writer).unwrap();
    let config = Config::default();
    let legacy = path.with_extension("db.search-0");
    std::fs::write(&legacy, b"old search format").unwrap();
    let cache = Cache::new(path.clone());
    cache
        .load(&config, |_, count, _| assert_eq!(count, 4))
        .unwrap();
    assert_eq!(cache.publication(), 1);
    assert!(!legacy.exists());
    let old = index::reader_at(&config, &path).unwrap();
    let old_names = cache.begin(&old).unwrap().unwrap();
    index::relocate(&writer, folder, root, OsStr::new("new-folder")).unwrap();
    index::relocate(&writer, kept, folder, OsStr::new("keep.pdf")).unwrap();
    let added = add(&writer, root, "new-file.txt", 0);
    index::remove(&writer, removed).unwrap();
    let fresh = index::reader_at(&config, &path).unwrap();
    let new_names = cache.begin(&fresh).unwrap().unwrap();
    assert!(Arc::ptr_eq(&old_names.base, &new_names.base));
    assert_eq!(new_names.count(), 4);
    assert!(new_names.find(removed).is_none());
    assert!(new_names.find(added).is_some());
    let (names, kept_position) = new_names.find(kept).unwrap();
    assert_eq!(
        names.prefix(names.entries[kept_position].directory),
        br"c:\new-folder\"
    );
    cache
        .load(&config, |_, count, _| assert_eq!(count, 4))
        .unwrap();
    assert_eq!(cache.publication(), 1);
    let reopened = Cache::new(path.clone());
    reopened
        .load(&config, |_, count, _| assert_eq!(count, 4))
        .unwrap();
    let reader = index::reader_at(&config, &path).unwrap();
    let mapped = reopened.begin(&reader).unwrap().unwrap();
    assert!(matches!(mapped.base.entries, Data::Mapped(..)));
    if let Extensions::Mapped { data, .. } = &mapped.base.extensions {
        let extension = mapped
            .base
            .extensions
            .name(mapped.base.extensions.id("txt").unwrap())
            .unwrap();
        let base = data.as_ptr() as usize;
        assert!((base..base + data.len()).contains(&(extension.as_ptr() as usize)));
    } else {
        panic!("Reopened cache copied the extension text");
    }
    assert_eq!(mapped.count(), 4);
    assert!(mapped.find(removed).is_none());
    assert!(mapped.find(added).is_some());
    for (filter, expected) in [(FileFilter::Text, vec![]), (FileFilter::Pdf, vec![kept])] {
        let options = Options {
            files: vec![filter],
            ..Default::default()
        };
        let parsed = Names::query("keep", &options).unwrap();
        let mut hits = Vec::new();
        mapped
            .stream(
                &reader,
                &parsed,
                &options,
                &Default::default(),
                48,
                None,
                |id| {
                    hits.push(id);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(hits, expected);
    }
    for (term, options, affects) in [
        ("unrelated", Options::default(), false),
        ("removed", Options::default(), true),
        ("new-file", Options::default(), true),
        (
            "new-file",
            Options {
                files: vec![FileFilter::Pdf],
                ..Default::default()
            },
            false,
        ),
        (
            "new-file",
            Options {
                files: vec![FileFilter::Text],
                ..Default::default()
            },
            true,
        ),
    ] {
        let query = Names::query(term, &options).unwrap();
        assert_eq!(
            mapped
                .affects_results(&old_names, &reader, &query, &options)
                .unwrap(),
            affects
        );
    }

    let date = date_fixture().0;
    let previous_revision = mapped.revision;
    writer
        .execute("UPDATE files SET created_delta=? WHERE id=?", (date, kept))
        .unwrap();
    let fresh = index::reader_at(&config, &path).unwrap();
    let view = reopened.begin(&fresh).unwrap().unwrap();
    assert_eq!(view.revision, previous_revision + 1);
    let options = Options::default();
    let parsed = Names::query("dc:2025-06-10", &options).unwrap();
    assert!(
        view.affects_results(&mapped, &fresh, &parsed, &options)
            .unwrap()
    );
    let mut hits = Vec::new();
    view.stream(
        &fresh,
        &parsed,
        &options,
        &Default::default(),
        48,
        None,
        |id| {
            hits.push(id);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(hits, [kept]);
}
