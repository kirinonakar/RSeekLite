use crate::{config, index, ntfs, search};
use std::{
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

#[test]
fn saved_filter_presets_round_trip_alongside_legacy_queries() {
    use config::{SavedFilter, SavedFolder, SearchPreset};

    let mut config: config::Config =
        serde_json::from_str(r#"{"filters":["ext:pdf","report"],"history":["recent"]}"#).unwrap();
    assert_eq!(
        config.filters,
        [
            SavedFilter::Query("ext:pdf".into()),
            SavedFilter::Query("report".into())
        ]
    );
    let unicode_folder = Path::new(r"C:\자료\보고서");
    let raw_folder = unicode_folder.join(OsString::from_wide(&[0xd800]));
    let preset = SearchPreset {
        query: String::new(),
        folder: Some(raw_folder.as_path().into()),
        body_enabled: true,
        body_query: "예산".into(),
        text: true,
        custom: true,
        extensions: "md;log".into(),
        case_sensitive: true,
        exclude_hidden: true,
        ..Default::default()
    };
    config.filters.push(SavedFilter::Preset(preset.clone()));
    config.filters.push(SavedFilter::Preset(SearchPreset {
        folder: Some(unicode_folder.into()),
        ..SearchPreset::default()
    }));
    let reloaded: config::Config =
        serde_json::from_slice(&serde_json::to_vec(&config).unwrap()).unwrap();
    assert_eq!(reloaded.filters, config.filters);
    assert_eq!(reloaded.history, ["recent"]);
    let SavedFilter::Preset(restored) = &reloaded.filters[2] else {
        panic!("expected a saved filter with options");
    };
    assert_eq!(restored, &preset);
    assert_eq!(PathBuf::from(restored.folder.as_ref().unwrap()), raw_folder);
    assert!(matches!(SavedFolder::from(unicode_folder), SavedFolder::Text(_)));
}

#[test]
fn raw_names_and_parent_updates() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    index::schema(&db).unwrap();
    let root = index::put(&db, 0, r"C:\Root".as_ref(), 16, None, None, None).unwrap();
    let parent = index::put(&db, root, "Old".as_ref(), 16, None, None, None).unwrap();
    let name = OsString::from_wide(&[0xd800, 0x2e, 0x74]);
    let id = index::put(&db, parent, &name, 0, None, None, None).unwrap();
    index::finish(&db, true).unwrap();
    index::relocate(&db, parent, root, "New".as_ref()).unwrap();
    assert_eq!(
        index::path(&db, id).unwrap(),
        std::path::Path::new(r"C:\Root\New").join(name)
    );
    let plan = search::plan(&db, "", &Default::default(), None).unwrap();
    assert!(
        search::stream(&db, &plan, Arc::new(AtomicBool::new(true)), |_| panic!(
            "cancelled row"
        ))
        .is_err()
    );
}
#[test]
fn file_filters_match_extensions_with_or_without_a_filename_query() {
    use search::FileFilter;

    let db = rusqlite::Connection::open_in_memory().unwrap();
    index::schema(&db).unwrap();
    let root = index::put(&db, 0, r"C:\Root".as_ref(), 16, None, None, None).unwrap();
    let text = index::put(&db, root, "notes.TXT".as_ref(), 0, None, None, None).unwrap();
    let log = index::put(&db, root, "archive.log".as_ref(), 0, None, None, None).unwrap();
    let office = index::put(&db, root, "report.HWPX".as_ref(), 0, None, None, None).unwrap();
    let pdf = index::put(&db, root, "manual.pdf".as_ref(), 0, None, None, None).unwrap();
    let folder = index::put(&db, root, "folder.txt".as_ref(), 16, None, None, None).unwrap();

    for (files, query, expected) in [
        (vec![FileFilter::Text], "", vec![log, text]),
        (vec![FileFilter::Office], "", vec![office]),
        (vec![FileFilter::Pdf], "", vec![pdf]),
        (vec![FileFilter::Text], "report OR notes", vec![text]),
        (vec![FileFilter::Text], "ext:pdf", vec![]),
        (
            vec![FileFilter::Text, FileFilter::Pdf, FileFilter::Folders],
            "",
            vec![log, root, folder, pdf, text],
        ),
        (
            vec![FileFilter::Office, FileFilter::Pdf],
            "manual OR report OR notes",
            vec![pdf, office],
        ),
        (
            vec![FileFilter::Custom("*.TXT; .PDF".into())],
            "",
            vec![pdf, text],
        ),
        (vec![FileFilter::Files], "ext:txt", vec![text]),
        (vec![FileFilter::Folders], "folder", vec![folder]),
    ] {
        let options = search::Options {
            files,
            ..Default::default()
        };
        let plan = search::plan(&db, query, &options, None).unwrap();
        let mut ids = Vec::new();
        search::stream(&db, &plan, Default::default(), |id| {
            ids.push(id);
            Ok(())
        })
        .unwrap();
        assert_eq!(ids, expected, "{query}");
    }
    let options = search::Options {
        files: vec![FileFilter::Custom(";".into())],
        ..Default::default()
    };
    assert!(search::plan(&db, "", &options, None).is_err());

    let options = search::Options {
        files: vec![FileFilter::Text, FileFilter::Pdf, FileFilter::Folders],
        content: Some(search::ContentSearch::SelectedTypes("example".into())),
        ..Default::default()
    };
    let plan = search::plan(&db, "", &options, None).unwrap();
    let candidates = db
        .prepare(&plan.sql)
        .unwrap()
        .query_map(rusqlite::params_from_iter(&plan.args), |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(candidates, [log, pdf, text]);
}

#[test]
fn hidden_filter_checks_disk_when_the_index_omits_attributes() {
    use std::{fs, os::windows::ffi::OsStrExt};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW};

    let root = tempfile::tempdir().unwrap();
    let hidden_path = root.path().join("first-hidden.txt");
    fs::write(&hidden_path, "hidden").unwrap();
    fs::write(root.path().join("second-visible.txt"), "visible").unwrap();
    let wide: Vec<_> = hidden_path.as_os_str().encode_wide().chain([0]).collect();
    assert_ne!(
        unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN) },
        0
    );

    let db = rusqlite::Connection::open_in_memory().unwrap();
    index::schema(&db).unwrap();
    let parent = index::put(&db, 0, root.path().as_os_str(), 16, None, None, None).unwrap();
    let hidden = index::put(
        &db,
        parent,
        "first-hidden.txt".as_ref(),
        2,
        None,
        None,
        None,
    )
    .unwrap();
    let visible = index::put(
        &db,
        parent,
        "second-visible.txt".as_ref(),
        0,
        None,
        None,
        None,
    )
    .unwrap();
    let mut opt = search::Options {
        exclude_hidden: true,
        ..Default::default()
    };
    let ids = |options: &search::Options, limit| {
        let plan = search::plan(&db, "ext:txt", options, limit).unwrap();
        let mut found = Vec::new();
        search::stream(&db, &plan, Default::default(), |id| {
            found.push(id);
            Ok(())
        })
        .unwrap();
        found
    };
    assert_eq!(ids(&opt, None), [visible]);

    let c = config::Config {
        attributes: false,
        ..Default::default()
    };
    db.execute(
        "INSERT INTO meta(key,value) VALUES('signature',?1)",
        [index::signature(&c).unwrap()],
    )
    .unwrap();
    db.execute("UPDATE files SET attr=0 WHERE id=?1", [hidden])
        .unwrap();
    assert_eq!(ids(&opt, Some(1)), [visible]);
    opt.exclude_hidden = false;
    assert_eq!(ids(&opt, None), [hidden, visible]);
}

#[test]
fn dev_folder_filter_excludes_matching_subtrees_and_index_roots() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    index::schema(&db).unwrap();
    let put = |parent, name: &str, attr| {
        index::put(&db, parent, name.as_ref(), attr, None, None, None).unwrap()
    };
    let root = put(0, r"C:\Project", 16);
    let separate_root = put(0, r"D:\Tools\.VENV\Lib", 16);
    let modules = put(root, "Node_Modules", 16);
    let nested = put(modules, "dist", 16);
    let dist = put(root, "distilled", 16);
    let direct = put(modules, "readme.md", 0);
    let indirect = put(nested, "readme.md", 0);
    let separate = put(separate_root, "readme.md", 0);
    let visible_file = put(dist, "readme.md", 0);
    let matching_file_name = put(root, "obj", 0);
    index::finish(&db, false).unwrap();

    let ids = |query, opt: &search::Options| {
        let plan = search::plan(&db, query, opt, None).unwrap();
        let mut matches = Vec::new();
        search::stream(&db, &plan, Default::default(), |id| {
            matches.push(id);
            Ok(())
        })
        .unwrap();
        matches
    };
    let mut opt = search::Options {
        sort: "id".into(),
        ..Default::default()
    };
    assert_eq!(
        ids("readme", &opt),
        [direct, indirect, separate, visible_file]
    );
    opt.exclude_dev = true;
    assert_eq!(
        ids("", &opt),
        [root, dist, visible_file, matching_file_name]
    );
    opt.files = vec![search::FileFilter::Text];
    assert_eq!(ids(r#"readme OR path:"C:\Project""#, &opt), [visible_file]);
}

#[test]
fn usn_bounds_and_sequence_id() {
    let mut b = [0; 64];
    b[..4].copy_from_slice(&64u32.to_le_bytes());
    b[4] = 2;
    b[8..16].copy_from_slice(&0xffff000000000123u64.to_le_bytes());
    b[16] = 7;
    b[56] = 2;
    b[58] = 60;
    b[60] = b'x';
    ntfs::records(&b, |r| {
        assert_eq!((r.frn, r.parent), (0xffff000000000123, 7));
        assert_eq!(r.name, "x");
        Ok(())
    })
    .unwrap();
    for n in 1..64 {
        assert!(ntfs::records(&b[..n], |_| Ok(())).is_err());
    }
    b[58] = 63;
    assert!(ntfs::records(&b, |_| Ok(())).is_err());
}
#[test]
fn language_overrides_and_drive_defaults() {
    assert!(config::korean("system", true));
    assert!(!config::korean("system", false));
    assert!(config::korean("ko", false));
    assert!(!config::korean("en", true));
    let mut c = config::Config::default();
    c.resolve().unwrap();
    assert!(c.all_drives);
    let drive = config::drives().remove(0);
    assert!(c.targets.contains(&drive));
    c.excluded_drives.push(drive.clone());
    c.resolve().unwrap();
    assert!(!c.targets.contains(&drive));
}
