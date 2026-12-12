use super::support::{cli, fixture, ok};
use std::{
    fs,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

#[test]
fn generation_replacement_and_corruption_recovery() {
    let (_t, root, home) = fixture();
    let old = ok(&home, &["--status"])["database"]
        .as_str()
        .unwrap()
        .to_string();
    fs::rename(root.join("Projects"), root.join("Moved")).unwrap();
    fs::write(&old, b"bad index").unwrap();
    assert!(!cli(&home, &["--search", "report"]).status.success());
    ok(&home, &["--reindex"]);
    assert!(
        ok(&home, &["--search", "report", "--json"])[0]["path"]
            .as_str()
            .unwrap()
            .contains("Moved")
    );
}
#[test]
fn compaction_reclaims_pages_and_preserves_search_index() {
    use rusqlite::Connection;

    let (_temp, _root, home) = fixture();
    let settings_path = home.join("settings.json");
    let mut settings: serde_json::Value =
        serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
    settings["trigram"] = true.into();
    fs::write(&settings_path, serde_json::to_vec(&settings).unwrap()).unwrap();
    let built = ok(&home, &["--reindex"]);
    let source = Path::new(built["database"].as_str().unwrap());
    let writer = Connection::open(source).unwrap();
    writer
        .execute_batch(
            "CREATE TABLE test_pages(value BLOB);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100)
             INSERT INTO test_pages SELECT zeroblob(4096) FROM n;
             DROP TABLE test_pages;",
        )
        .unwrap();
    let revision = |db: &Connection| -> i64 {
        db.query_row(
            "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name='search_changes'),0)",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    writer
        .execute("UPDATE files SET size=size+1 WHERE size IS NOT NULL", [])
        .unwrap();
    let stamp = revision(&writer);
    drop(writer);
    let simple = ["--search", "report", "--sort", "size", "--json"];
    let advanced = ["--search", "ext:pdf report", "--json"];
    let before = [ok(&home, &simple), ok(&home, &advanced)];

    let result = ok(&home, &["--compact-index"]);
    let compacted = Path::new(result["database"].as_str().unwrap());
    assert_ne!(compacted, source);
    assert!(result["after_bytes"].as_u64().unwrap() < result["before_bytes"].as_u64().unwrap());
    let db = Connection::open(compacted).unwrap();
    assert_eq!(revision(&db), stamp);
    assert_eq!(
        db.pragma_query_value(None, "quick_check", |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    let cache = compacted.with_extension(format!("db.search-v5-{stamp}"));
    assert!(cache.is_file());
    assert_eq!([ok(&home, &simple), ok(&home, &advanced)], before);
    assert!(!source.exists());
}

#[test]
fn development_folder_exclusions_are_independent() {
    let (_t, root, home) = fixture();
    let contents = [
        "Projects/OBJ/child/preset-marker.txt",
        "Projects/.venv/preset-marker-hidden-env.txt",
        "Projects/venv/preset-marker-env.txt",
        "Projects/obj-backup/preset-marker.txt",
    ];
    for path in contents {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"").unwrap();
    }
    fs::write(root.join("obj"), b"").unwrap();

    let settings_path = home.join("settings.json");
    let mut settings: serde_json::Value =
        serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
    let search_count = |query| {
        ok(&home, &["--search", query, "--json"])
            .as_array()
            .unwrap()
            .len()
    };
    for (excluded, expected) in [
        (serde_json::json!(["obj", ".venv"]), 2),
        (serde_json::json!([".venv"]), 3),
        (serde_json::json!([]), 4),
    ] {
        settings["excluded_folder_names"] = excluded;
        fs::write(&settings_path, serde_json::to_vec(&settings).unwrap()).unwrap();
        ok(&home, &["--reindex"]);
        assert_eq!(search_count("preset-marker"), expected);
        assert_eq!(search_count("preset-marker-env"), 1);
        assert_eq!(
            search_count("preset-marker-hidden-env"),
            usize::from(expected == 4)
        );
        assert_eq!(search_count("file: obj"), 1);
    }

    settings["excluded_folder_names"] = serde_json::json!(["obj"]);
    fs::write(&settings_path, serde_json::to_vec(&settings).unwrap()).unwrap();
    let nested_root = root.join("Projects/OBJ/child");
    let built = ok(
        &home,
        &["--reindex", "--root", nested_root.to_str().unwrap()],
    );
    assert_eq!(built["indexed"], 0);
    assert_eq!(search_count("preset-marker"), 0);
}

#[test]
fn indexes_app_folders_and_hidden_system_files() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, SetFileAttributesW,
    };

    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("Local");
    let home = root.join("RSeekLite");
    let scratch = home.join("scratch");
    let store = root.join("CustomIndex");
    fs::create_dir_all(&scratch).unwrap();
    fs::create_dir_all(&store).unwrap();
    fs::write(
        home.join("settings.json"),
        serde_json::to_vec(&serde_json::json!({"index_dir": store})).unwrap(),
    )
    .unwrap();

    let report = scratch.join("hidden-system-report.txt");
    fs::write(&report, b"example").unwrap();
    for path in [&home, &report] {
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        assert_ne!(
            unsafe {
                SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)
            },
            0
        );
    }
    fs::write(store.join("files-user-notes.db"), b"example").unwrap();
    fs::write(scratch.join(".rseeklite-tmp-Ab1Cd2"), b"temp").unwrap();
    fs::write(scratch.join("etilqs_0123456789abcde"), b"temp").unwrap();
    fs::write(scratch.join("etilqs_notes.txt"), b"user file").unwrap();
    fs::write(root.join("engine.txt"), b"user file").unwrap();
    ok(&home, &["--reindex", "--root", root.to_str().unwrap()]);

    let search = |q| ok(&home, &["--search", q, "--json"]);
    for (query, path) in [
        ("folder:RSeekLite", &home),
        ("folder:CustomIndex", &store),
        ("hidden-system-report", &report),
        ("hidden:yes system:yes hidden-system-report", &report),
        ("files-user-notes", &store.join("files-user-notes.db")),
        ("engine.txt", &root.join("engine.txt")),
        ("settings.json", &home.join("settings.json")),
        ("etilqs_notes", &scratch.join("etilqs_notes.txt")),
    ] {
        let hits = search(query);
        assert_eq!(hits.as_array().unwrap().len(), 1, "{query}");
        assert_eq!(hits[0]["path"], path.to_str().unwrap(), "{query}");
    }
    for query in [
        "rseeklite-tmp-",
        "etilqs_0123456789abcde",
        "writer.lock",
        "current",
        "index-update.txt",
    ] {
        assert_eq!(search(query), serde_json::json!([]), "{query}");
    }
    assert_eq!(search("files-").as_array().unwrap().len(), 1);
}

#[test]
fn live_create_rename_move_delete_and_shutdown() {
    let (_t, root, home) = fixture();
    let excluded = root.join("Projects/obj");
    fs::create_dir(&excluded).unwrap();
    fs::write(excluded.join("preset-offline.txt"), b"old").unwrap();
    ok(&home, &["--reindex"]);
    let settings_path = home.join("settings.json");
    let mut settings: serde_json::Value =
        serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
    settings["excluded_folder_names"] = serde_json::json!(["obj"]);
    fs::write(&settings_path, serde_json::to_vec(&settings).unwrap()).unwrap();
    let mut host = Command::new(env!("CARGO_BIN_EXE_RSeekLite"))
        .arg("--tray")
        .arg("--data-dir")
        .arg(&home)
        .spawn()
        .unwrap();
    struct Cleanup<'a>(&'a mut std::process::Child);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let host = Cleanup(&mut host);
    let until = Instant::now() + Duration::from_secs(10);
    while !home.join("tray.lock").exists() {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    }
    thread::sleep(Duration::from_millis(350));
    let await_result = |q: &str, n: usize| {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if ok(&home, &["--search", q, "--json"])
                .as_array()
                .unwrap()
                .len()
                == n
            {
                break;
            }
            assert!(Instant::now() < until, "{q} expected {n}");
            thread::sleep(Duration::from_millis(60));
        }
    };
    fs::write(root.join("watch-a.txt"), b"new").unwrap();
    await_result("watch-a", 1);
    fs::rename(root.join("watch-a.txt"), root.join("Projects/watch-b.txt")).unwrap();
    await_result("watch-b", 1);
    await_result("watch-a", 0);
    fs::remove_file(root.join("Projects/watch-b.txt")).unwrap();
    await_result("watch-b", 0);

    await_result("preset-offline", 0);
    fs::write(excluded.join("preset-live.txt"), b"new").unwrap();
    let included = root.join("Projects/included");
    fs::rename(&excluded, &included).unwrap();
    await_result("preset-live", 1);
    await_result("preset-offline", 1);
    fs::rename(&included, &excluded).unwrap();
    await_result("preset-live", 0);
    await_result("preset-offline", 0);

    assert!(cli(&home, &["--quit"]).status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(30));
    }
}
