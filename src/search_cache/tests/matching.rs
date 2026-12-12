use super::*;
use crate::search_cache::{incremental::LiteralQuery, query::regex_prefilters};

#[test]
fn option_and_metadata_searches_match_sql() {
    let db = Connection::open_in_memory().unwrap();
    index::schema(&db).unwrap();
    let root = add(&db, 0, r"C:\Workspace\", 16);
    let mixed = add(&db, root, "MiXeD", 16);
    let greek = add(&db, mixed, "ΟΣ", 16);
    let (start, end) = date_fixture();
    index::put(
        &db,
        mixed,
        OsStr::new("Report.TXT"),
        0,
        Some(2048),
        Some(end),
        Some(start),
    )
    .unwrap();
    index::put(
        &db,
        mixed,
        OsStr::new("report-final.txt"),
        2,
        Some(512),
        Some(start),
        Some(end),
    )
    .unwrap();
    index::put(
        &db,
        greek,
        OsStr::new("ΟΣA.σ"),
        4,
        Some(99),
        Some(start - 1),
        Some(start - 1),
    )
    .unwrap();
    add(&db, greek, "NoExtension", 0);
    add(&db, root, "İSTANBUL.pdf", 0);
    add(&db, root, "LongſExample.txt", 0);
    index::finish(&db, true).unwrap();
    let count = db
        .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
        .unwrap();
    let names = Names::load(&db, count, &Default::default(), 32 * 1024 * 1024).unwrap();
    names.prepare_path_order(&Default::default());
    let view = View {
        base: Arc::new(names),
        overlay: None,
        revision: 0,
    };
    let cases = [
        (
            "Report",
            Options {
                case: true,
                ..Default::default()
            },
        ),
        (
            "REPORT",
            Options {
                case: true,
                ..Default::default()
            },
        ),
        (
            "Report",
            Options {
                word: true,
                ..Default::default()
            },
        ),
        (
            "Report",
            Options {
                word: true,
                case: true,
                ..Default::default()
            },
        ),
        (
            "*.TXT",
            Options {
                case: true,
                ..Default::default()
            },
        ),
        (
            r"^(report|longs).*\.txt$",
            Options {
                regex: true,
                ..Default::default()
            },
        ),
        (
            r"^C:\\Workspace\\MiXeD\\Report\.TXT$",
            Options {
                regex: true,
                case: true,
                path: true,
                ..Default::default()
            },
        ),
        (
            r"MiXeD\Report",
            Options {
                path: true,
                case: true,
                ..Default::default()
            },
        ),
        (
            r"mixed\report",
            Options {
                path: true,
                ..Default::default()
            },
        ),
        (
            r"ος\οσa",
            Options {
                path: true,
                ..Default::default()
            },
        ),
        (
            "file:Report path:MiXeD",
            Options {
                path: true,
                case: true,
                ..Default::default()
            },
        ),
        (
            "dc:2025-06-10 dm:>=2025-06-10",
            Options {
                files: vec![FileFilter::Text],
                ..Default::default()
            },
        ),
        ("dm:2025-06-10 | dc:>2025-06-10", Options::default()),
        ("dm:<=2025-06-10", Options::default()),
        ("dc:<2025-06-10 OR system:yes", Options::default()),
        ("NOT dc:2025-06-10", Options::default()),
        ("drive:C size:>=1kb hidden:no", Options::default()),
        ("NOT size:>1", Options::default()),
        ("NOT ext:pdf OR folder:MiXeD", Options::default()),
        ("NOT *.txt", Options::default()),
        (
            "ext:pdf OR hidden:yes",
            Options {
                files: vec![FileFilter::Text, FileFilter::Pdf],
                ..Default::default()
            },
        ),
    ];
    for (query, options) in cases {
        for (sort, desc) in [("name", false), ("path", false), ("path", true)] {
            let options = Options {
                sort: sort.into(),
                desc,
                ..options.clone()
            };
            let parsed = Names::query(query, &options).unwrap();
            let mut cached = Vec::new();
            view.stream(
                &db,
                &parsed,
                &options,
                &Default::default(),
                48,
                None,
                |id| {
                    cached.push(id);
                    Ok(())
                },
            )
            .unwrap();
            let plan = search::plan(&db, query, &options, None).unwrap();
            let mut sqlite = Vec::new();
            search::stream(&db, &plan, Default::default(), |id| {
                sqlite.push(id);
                Ok(())
            })
            .unwrap();
            assert_eq!(cached, sqlite, "{query:?} sorted by {sort}, desc={desc}");
        }
    }
    let opts = Options {
        regex: true,
        ..Default::default()
    };
    assert!(
        Names::query(r"^report.*\.txt$", &opts)
            .unwrap()
            .narrow
            .is_some()
    );
    assert!(Names::query(r"report|.*", &opts).unwrap().narrow.is_none());
    let regex = search::text_pattern(r"(?i).*bd[0-9]+\.txt$", &opts)
        .unwrap()
        .unwrap();
    assert_eq!(
        regex_prefilters(&regex, false),
        (Some(".txt".into()), Some("bd".into()))
    );
}

#[test]
fn cached_search_matches_sql_filters_and_order() {
    let db = Connection::open_in_memory().unwrap();
    index::schema(&db).unwrap();
    index::finish(&db, true).unwrap();
    let root = add(&db, 0, r"C:\", 16);
    let nested = add(&db, root, "DOC", 16);
    let dev = add(&db, nested, "node_modules", 16);
    let dev_child = add(&db, dev, "lib", 16);
    let nested_root = add(&db, 0, r"C:\DOC", 16);
    add(&db, root, "doc-old.txt", 0);
    let a = add(&db, nested, "Report A.txt", 0);
    let b = add(&db, nested_root, "report a.TXT", 0);
    db.execute("UPDATE files SET size=10,mtime=20 WHERE id=?", [a])
        .unwrap();
    db.execute("UPDATE files SET size=0,mtime=-1 WHERE id=?", [b])
        .unwrap();
    add(&db, dev_child, "report a.txt", 0);
    add(&db, nested, "숨김_report.txt", 2);
    add(&db, root, "Équipe-report.txt", 0);
    add(&db, root, "Êquipe-report.txt", 0);
    add(&db, root, "équipe-report.txt", 0);
    add(&db, root, "report.PDF", 0);
    add(&db, root, "report.DOCX", 0);
    add(&db, root, "report.Σ", 0);
    add(&db, root, "report.pdf.backup", 0);
    add(&db, root, "report.pdf", 16);
    add(&db, root, ".pdf", 0);
    let count = db
        .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
        .unwrap();
    let names = Names::load(&db, count, &Default::default(), 32 * 1024 * 1024).unwrap();
    names.prepare_path_order(&Default::default());
    let cache = View {
        base: Arc::new(names),
        overlay: None,
        revision: 0,
    };
    for query in [
        "",
        "report",
        "REPORT txt",
        "\"report a\"",
        "équipe",
        "숨김",
        "missing",
        "ext:.pdf;txt",
        "report AND ext:docx;pdf ext:pdf",
    ] {
        for (sort, desc) in [
            ("name", false),
            ("name", true),
            ("path", false),
            ("path", true),
            ("size", false),
            ("size", true),
            ("date", false),
            ("date", true),
        ] {
            for opt in [
                Options::default(),
                Options {
                    files: vec![FileFilter::Files],
                    exclude_dev: true,
                    exclude_hidden: true,
                    ..Default::default()
                },
                Options {
                    files: vec![FileFilter::Text, FileFilter::Office],
                    exclude_dev: true,
                    exclude_hidden: true,
                    ..Default::default()
                },
                Options {
                    files: vec![FileFilter::Folders, FileFilter::Pdf],
                    ..Default::default()
                },
                Options {
                    files: vec![FileFilter::Files, FileFilter::Pdf],
                    ..Default::default()
                },
                Options {
                    files: vec![FileFilter::Custom("*.PDF; .σ; backup".into())],
                    ..Default::default()
                },
                Options {
                    files: vec![FileFilter::Pdf, FileFilter::Custom(" ".into())],
                    ..Default::default()
                },
            ] {
                let opt = Options {
                    sort: sort.into(),
                    desc,
                    ..opt
                };
                let plan = search::plan(&db, query, &opt, None).unwrap();
                let mut sql = Vec::new();
                search::stream(&db, &plan, Default::default(), |id| {
                    sql.push(id);
                    Ok(())
                })
                .unwrap();
                let parsed = Names::query(query, &opt).unwrap();
                let mut actual = Vec::new();
                assert!(
                    cache
                        .stream(&db, &parsed, &opt, &Default::default(), 2, None, |id| {
                            actual.push(id);
                            Ok(())
                        })
                        .unwrap()
                );
                assert_eq!(actual, sql, "{query:?} sorted by {sort}, desc={desc}");
            }
        }
    }
    let invalid = Options {
        files: vec![FileFilter::Custom("*".into())],
        ..Default::default()
    };
    assert!(Names::query("report", &invalid).is_none());
    assert!(search::plan(&db, "report", &invalid, None).is_err());
}

#[test]
fn incremental_candidates_require_a_proven_subset() {
    let opt = Options {
        incremental: true,
        ..Default::default()
    };
    let key =
        |text: &str, rev, opt: &Options| LiteralQuery::new(rev, &Names::query(text, opt)?, opt);
    let old = key("rep", 1, &opt).unwrap();
    assert!(key("report 2026", 1, &opt).unwrap().narrows(&old));
    for text in [
        "re",
        "repo|other",
        "rep !draft",
        "rep*.txt",
        "path:rep",
        "ext:txt rep",
    ] {
        assert!(
            !key(text, 1, &opt).is_some_and(|q| q.narrows(&old)),
            "{text}"
        );
    }
    assert!(!key("report", 2, &opt).unwrap().narrows(&old));
    for other in [
        Options {
            exclude_hidden: true,
            ..opt.clone()
        },
        Options {
            case: true,
            ..opt.clone()
        },
        Options {
            regex: true,
            ..opt.clone()
        },
        Options {
            folder: Some(r"C:\".into()),
            ..opt.clone()
        },
    ] {
        assert!(!key("report", 1, &other).is_some_and(|q| q.narrows(&old)));
    }
}

#[test]
fn selective_and_broad_searches_match_exact_sorted_results() {
    let mut db = Connection::open_in_memory().unwrap();
    index::schema(&db).unwrap();
    let tx = db.transaction().unwrap();
    let parent = add(&tx, 0, r"C:\", 16);
    for i in (0..20_000).rev() {
        add(&tx, parent, &format!("report-{i:05}.txt"), 0);
    }
    add(&tx, parent, "ab", 0);
    add(&tx, parent, "aba", 0);
    add(&tx, parent, "ababa", 0);
    // The contiguous name buffer must never join initials from two files.
    add(&tx, parent, "endㅎ", 0);
    add(&tx, parent, "ㄱstart", 0);
    add(&tx, parent, "한글.txt", 0);
    add(&tx, parent, "한글", 0);
    add(&tx, parent, "ᆯstart", 0);
    index::finish(&tx, false).unwrap();
    index::enable_search_changes(&tx).unwrap();
    tx.commit().unwrap();
    let names = Names::load(&db, 20_009, &Default::default(), 32 * 1024 * 1024).unwrap();
    names.prepare_path_order(&Default::default());
    let base = Base {
        names: Arc::new(names),
        revision: 0,
    };
    add(&db, parent, "report-00000-NEW.txt", 0);
    let view = View::with_changes(&base, &db, 1, None).unwrap().unwrap();
    for (term, desc, limit) in [
        ("report-00", false, None),
        ("report-000", true, Some(48)),
        ("report-000 txt", false, None),
        ("report-0", true, None),
        ("ababa", false, None),
        ("ㅎㄱ", false, None),
        ("initial:ㅎㄱ", true, Some(48)),
        ("report", false, Some(48)),
        ("report", true, Some(48)),
        ("report", false, Some(0)),
        ("", false, Some(48)),
        ("ext:txt", true, Some(48)),
    ] {
        let options = Options {
            sort: "path".into(),
            incremental: true,
            desc,
            ..Default::default()
        };
        let plan = search::plan(&db, term, &options, limit).unwrap();
        let mut sql = Vec::new();
        search::stream(&db, &plan, Default::default(), |id| {
            sql.push(id);
            Ok(())
        })
        .unwrap();
        let mut cached = Vec::new();
        let query = Names::query(term, &options).unwrap();
        view.stream(
            &db,
            &query,
            &options,
            &Default::default(),
            48,
            limit,
            |id| {
                cached.push(id);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(cached, sql, "{term} desc={desc} limit={limit:?}");
    }
}
