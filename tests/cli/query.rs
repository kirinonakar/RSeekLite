use super::support::{cli, fixture, ok};
use std::{fs, path::Path};

#[test]
fn query_language_and_unicode() {
    let (_t, _root, home) = fixture();
    for (q, n) in [
        ("report", 1),
        ("*.PDF", 1),
        ("ext:pdf;txt", 2),
        ("file: size:>4", 1),
        ("folder: Projects", 1),
        ("report | notes", 2),
        ("ext:pdf !report", 0),
        ("path:Projects file:", 1),
        ("보고서", 1),
        ("dc:today file:", 2),
    ] {
        assert_eq!(
            ok(&home, &["--search", q, "--json"])
                .as_array()
                .unwrap()
                .len(),
            n,
            "{q}"
        );
    }
    assert_eq!(
        ok(&home, &["--search", "report", "--case", "--json"]),
        serde_json::json!([])
    );
    let plain = cli(&home, &["--search", "file:", "--sort", "path", "--desc"]);
    assert!(plain.status.success());
    let json = ok(
        &home,
        &["--search", "file:", "--sort", "path", "--desc", "--json"],
    );
    let expected: Vec<_> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        String::from_utf8(plain.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        cli(&home, &["--search", "[", "--regex"]).status.code(),
        Some(2)
    );
}

#[test]
fn everything_date_ranges_include_both_days_in_sqlite_and_saved_search() {
    use chrono::{Local, TimeZone};
    use std::time::{Duration, UNIX_EPOCH};

    let (_temp, root, home) = fixture();
    let dates = [
        ("before", (2025, 12, 31, 23, 59, 59)),
        ("start", (2026, 1, 1, 0, 0, 0)),
        ("inside", (2026, 7, 9, 12, 30, 0)),
        ("end", (2026, 10, 12, 23, 59, 59)),
        ("after", (2026, 10, 13, 0, 0, 0)),
    ];
    for (directory, (year, month, day, hour, minute, second)) in dates {
        let directory = root.join(directory);
        fs::create_dir(&directory).unwrap();
        let file = fs::File::create(directory.join("tip.txt")).unwrap();
        let time = Local
            .with_ymd_and_hms(year, month, day, hour, minute, second)
            .unwrap();
        let time = UNIX_EPOCH + Duration::from_secs(time.timestamp() as u64);
        file.set_times(fs::FileTimes::new().set_modified(time))
            .unwrap();
    }
    for action in ["--reindex", "--compact-index"] {
        ok(&home, &[action]);
        for (query, expected) in [
            (
                "tip.txt dm:2026-01-01..2026-10-12",
                &["end", "inside", "start"][..],
            ),
            (
                "tip.txt date-modified:2026-07..2026-10-12",
                &["end", "inside"][..],
            ),
            ("tip.txt dm:2026-01-01;2026-10-12", &["end", "start"][..]),
            ("tip.txt dmmonth:july", &["inside"][..]),
            (
                "tip.txt <dm:2026-01-01|dm:2026-10-12>",
                &["end", "start"][..],
            ),
            (
                "tip.txt !<dm:<2026-01-01 | dm:>2026-10-12>",
                &["end", "inside", "start"][..],
            ),
        ] {
            let hits = ok(&home, &["--search", query, "--sort", "path", "--json"]);
            let folders: Vec<_> = hits
                .as_array()
                .unwrap()
                .iter()
                .map(|hit| {
                    Path::new(hit["path"].as_str().unwrap())
                        .parent()
                        .unwrap()
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                })
                .collect();
            assert_eq!(folders, expected, "{action}: {query}");
        }
    }
}

#[test]
fn everything_operators_properties_and_inline_content() {
    let (_temp, root, home) = fixture();
    for (name, body) in [
        ("test-A.txt", "red and blue"),
        ("test-B.txt", "red only"),
        ("test-C.md", "blue only"),
        ("End", ""),
    ] {
        fs::write(root.join(name), body).unwrap();
    }
    fs::create_dir(root.join("empty")).unwrap();
    ok(&home, &["--reindex"]);
    for (query, expected) in [
        (
            "test- ext:txt|ext:md",
            &["test-A.txt", "test-B.txt", "test-C.md"][..],
        ),
        ("test- !<ext:md|case:stem:test-B>", &["test-A.txt"][..]),
        (
            "regex:^test-(A|B)\\.txt$",
            &["test-A.txt", "test-B.txt"][..],
        ),
        ("test- ext:t?t size:11..12 path:test-A", &["test-A.txt"][..]),
        ("whole:End file: ext:", &["End"][..]),
        (
            "test- ext:txt content:red !content:blue count:1",
            &["test-B.txt"][..],
        ),
        ("test- content:<red blue>", &["test-A.txt"][..]),
        ("empty: whole:empty", &["empty"][..]),
    ] {
        let hits = ok(&home, &["--search", query, "--json"]);
        let names: Vec<_> = hits
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, expected, "{query}");
    }
    let scoped = format!("parent:\"{}\" folder: whole:empty", root.display());
    let hits = ok(&home, &["--search", &scoped, "--json"]);
    assert_eq!(hits.as_array().unwrap().len(), 1);
}
#[test]
fn regex_inlines_case_and_accepts_pasted_filename_escaping() {
    let (_temp, root, home) = fixture();
    for name in ["BD12.TXT", "prefixbd007.txt", "bd3-copy.txt", "bd4.log"] {
        fs::write(root.join(name), b"").unwrap();
    }
    // The first pass uses SQLite and the second uses the persisted search cache.
    for action in ["--reindex", "--compact-index"] {
        ok(&home, &[action]);
        for pattern in [r"(?i).*bd[0-9]+\.txt$", r"(?i).\*bd[0-9]+\\.txt$"] {
            let result = ok(&home, &["--search", pattern, "--regex", "--case", "--json"]);
            let names = result
                .as_array()
                .unwrap()
                .iter()
                .map(|hit| hit["name"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(names, ["BD12.TXT", "prefixbd007.txt"]);
        }
        let untouched = ok(
            &home,
            &[
                "--search",
                r"(?i).\*bd[0-9]+\\.txt$",
                "--regex",
                "--path",
                "--json",
            ],
        );
        assert_eq!(untouched, serde_json::json!([]));
    }
}

#[test]
fn hangul_initials_and_relevance_match_with_or_without_the_saved_cache() {
    let (_temp, root, home) = fixture();
    for name in [
        "한글.txt",
        "한국.md",
        "한-글.txt",
        "한글.txt",
        "annual_report.xlsx",
        "myreports_backup.txt",
        "report_2026.xlsx",
        "report.pdf",
        "report",
    ] {
        fs::write(root.join(name), b"").unwrap();
    }
    let names = |hits: serde_json::Value| {
        hits.as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    for action in ["--reindex", "--compact-index"] {
        ok(&home, &[action]);
        for query in ["initial:ㅎㄱ ext:txt", "ㅎㄱ ext:txt", "ᄒᄀ ext:txt"] {
            assert_eq!(
                names(ok(&home, &["--search", query, "--json"])),
                ["한글.txt", "한글.txt"],
                "{query}",
            );
        }
        assert_eq!(
            names(ok(&home, &["--search", "ㅎㄱ", "--regex", "--json"])),
            Vec::<String>::new(),
        );
        assert_eq!(
            names(ok(
                &home,
                &[
                    "--search",
                    "report",
                    "--sort",
                    "relevance",
                    "--limit",
                    "5",
                    "--json"
                ]
            )),
            [
                "report",
                "report.pdf",
                "report_2026.xlsx",
                "annual_report.xlsx",
                "보고서 Report.PDF"
            ],
        );
        assert_eq!(
            names(ok(
                &home,
                &[
                    "--search",
                    "report",
                    "--sort",
                    "relevance",
                    "--desc",
                    "--limit",
                    "1",
                    "--json"
                ]
            )),
            ["myreports_backup.txt"],
        );
    }
}
