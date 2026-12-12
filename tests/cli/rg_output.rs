use super::support::{cli, fixture, ok};
use std::fs;

#[test]
fn rg_word_paths_counts_inversion_only_matching_and_asymmetric_context() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let home = temp.path().join("data");
    fs::create_dir_all(&root).unwrap();
    let file = root.join("data.txt");
    fs::write(&file, "preface\r\nfoobar\nfoo foo\rnext\nend\n").unwrap();
    let plain = |args: &[&str]| {
        let out = cli(&home, args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    for indexed in [false, true] {
        if indexed {
            ok(&home, &["--reindex", "--root", root.to_str().unwrap()]);
        }
        assert_eq!(plain(&["-w", "-l", "foo"]), format!("{}\n", file.display()));
        assert_eq!(
            plain(&["foo", "-w", "-c"]),
            format!("{}:1\n", file.display())
        );
        assert_eq!(
            plain(&["foo", "-w", "-c", "-o"]),
            format!("{}:2\n", file.display())
        );
        assert_eq!(
            plain(&["-o", "foo", "-w", "-B1", "-A", "2"]),
            format!(
                "{}\n2-foobar\n3:foo\n3:foo\n4-next\n5-end\n",
                file.display()
            )
        );
        assert_eq!(
            plain(&["--content", "foo", "--rg", "-v", "-F"]),
            format!("{}\n1:preface\n4:next\n5:end\n", file.display())
        );
        let hits = ok(&home, &["foo", "--count", "--json"]);
        assert_eq!(hits[0]["match_count"], 2);
        assert!(hits[0].get("matches").is_none());
        assert_eq!(
            ok(&home, &["foo", "-v", "-l", "--json"])[0]["name"],
            "data.txt"
        );
        let empty = cli(&home, &["foo", "-l", "--limit", "0"]);
        assert_eq!(empty.status.code(), Some(1));
        assert!(empty.stdout.is_empty());
    }
}

#[test]
fn rg_keeps_context_across_match_free_chunks_and_long_lines() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let home = temp.path().join("data");
    fs::create_dir_all(&root).unwrap();
    let text = format!(
        "{}{}\r\nlast\r\nneedle\n{}\nend",
        "x\r\n".repeat(90_000),
        "y".repeat(330_000),
        "z".repeat(330_000)
    );
    fs::write(root.join("big.txt"), text).unwrap();
    let hits = ok(&home, &["needle", "-C2", "--json"]);
    let lines = hits[0]["matches"].as_array().unwrap();
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0]["truncated"], true);
    assert_eq!(lines[1]["text"], "last");
    assert_eq!(lines[2]["line_number"], 90_003);
    assert_eq!(lines[3]["truncated"], true);
    assert_eq!(lines[4]["text"], "end");
    let hits = ok(&home, &["y{3}$", "-o", "--json"]);
    assert_eq!(hits[0]["matches"][0]["text"], "yyy");
}

#[test]
fn rg_context_merges_overlapping_windows_and_distinguishes_nonmatching_lines() {
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let home = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let file = root.join("lines.txt");
    fs::write(
        &file,
        "first\r\nneedle A\r\nbetween\r\nneedle B\rafter\nfar\naway\nbefore\nneedle C",
    )
    .unwrap();
    fs::write(root.join("nonmatch.txt"), "nothing").unwrap();
    let args = ["-C", "1", "-g", "*.txt", "needle", "-F"];
    let expected = format!(
        "{}\n1-first\n2:needle A\n3-between\n4:needle B\n5-after\n--\n8-before\n9:needle C\n",
        file.display()
    );
    for indexed in [false, true] {
        if indexed {
            ok(&home, &["--reindex", "--root", root.to_str().unwrap()]);
        }
        let output = cli(&home, &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        let hits = ok(&home, &["needle", "--context", "1", "--json"]);
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(
            hits[0]["matches"],
            json!([
                {"line_number":1,"text":"first","context":true},
                {"line_number":2,"text":"needle A","match_start":0,"match_end":6,"byte_offset":7},
                {"line_number":3,"text":"between","context":true},
                {"line_number":4,"text":"needle B","match_start":0,"match_end":6,"byte_offset":26},
                {"line_number":5,"text":"after","context":true},
                {"line_number":8,"text":"before","context":true},
                {"line_number":9,"text":"needle C","match_start":0,"match_end":6,"byte_offset":57}
            ])
        );
        let zero = ok(&home, &["needle", "-C", "0", "--json"]);
        assert_eq!(zero, ok(&home, &["needle", "--json"]));
    }
    assert!(
        !cli(&home, &["--content", "needle", "-C", "1"])
            .status
            .success()
    );
    assert!(
        !cli(&home, &["--content", "needle", "-g", "*.txt"])
            .status
            .success()
    );
    assert!(!cli(&home, &["needle", "-C", "-1"]).status.success());
    assert!(!cli(&home, &["needle", "-g", "["]).status.success());
}

#[test]
fn rg_search_returns_numbered_regex_matches_in_plain_and_json_output() {
    use serde_json::json;

    let (_temp, root, home) = fixture();
    let log = root.join("server.log");
    fs::write(&log, "skip\r\nERROR 42\r\nerror 43\r\nERROR 7").unwrap();
    let mut utf16 = vec![0xff, 0xfe];
    utf16.extend("skip\r\n한글 42".encode_utf16().flat_map(u16::to_le_bytes));
    fs::write(root.join("utf16.txt"), utf16).unwrap();
    let long_line = format!("{} ERROR 19", "가".repeat(30_000));
    fs::write(root.join("long.txt"), format!("first\n{long_line}\nlast\n")).unwrap();
    fs::write(root.join("meeting.rtf"), br"{\rtf1 first\par ERROR 13}").unwrap();
    ok(&home, &["--reindex"]);

    let plain = cli(
        &home,
        &["--content", "^ERROR [0-9]+$", "--rg", "--ext", "log"],
    );
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    // A bare pattern means --content PATTERN --rg.
    let shorthand = cli(&home, &["^ERROR [0-9]+$", "--ext", "log"]);
    assert!(shorthand.status.success());
    assert_eq!(shorthand.stdout, plain.stdout);
    assert_eq!(
        String::from_utf8(plain.stdout).unwrap(),
        format!("{}\n2:ERROR 42\n3:error 43\n4:ERROR 7\n", log.display())
    );
    let insensitive = ok(
        &home,
        &[
            "--search",
            "server.log",
            "--content",
            "^ERROR [0-9]+$",
            "--rg",
            "-i",
            "--json",
        ],
    );
    assert_eq!(insensitive[0]["matches"].as_array().unwrap().len(), 3);
    assert_eq!(
        insensitive[0]["matches"][1],
        json!({"line_number":3,"text":"error 43","match_start":0,"match_end":8,"byte_offset":16})
    );
    let unicode = ok(&home, &["--content", "^한글.*42$", "--rg", "--json"]);
    assert_eq!(
        unicode[0]["matches"][0],
        json!({"line_number":2,"text":"한글 42","match_start":0,"match_end":9,"byte_offset":6})
    );
    let long = ok(&home, &["--content", "ERROR 19$", "--rg", "--json"]);
    assert_eq!(
        long[0]["matches"][0],
        json!({"line_number":2,"text":long_line,"match_start":90001,"match_end":90009,"byte_offset":90007})
    );
    let trimmed = cli(&home, &["--content", "ERROR 19$", "--rg", "--ext", "txt"]);
    assert!(trimmed.status.success());
    assert_eq!(
        String::from_utf8(trimmed.stdout).unwrap(),
        format!(
            "{}\n2:...{} ERROR 19\n",
            root.join("long.txt").display(),
            "가".repeat(99)
        )
    );
    for _ in 0..2 {
        let office = ok(
            &home,
            &[
                "--content",
                "^ERROR 13$",
                "--rg",
                "--types",
                "office",
                "--json",
            ],
        );
        assert_eq!(
            office[0]["matches"][0],
            json!({"line_number":2,"text":"ERROR 13","match_start":0,"match_end":8,"byte_offset":5})
        );
    }
    assert!(!cli(&home, &["--content", "[", "--rg"]).status.success());
}

#[test]
fn rg_streams_overlong_lines_and_preserves_regex_boundaries() {
    use serde_json::json;

    let (_temp, root, home) = fixture();
    let path = root.join("minified.json");
    let long = format!(
        "BEGIN {}한글 marker {} END",
        "x".repeat((256 << 10) - 9),
        "x".repeat(1 << 20),
    );
    fs::write(&path, format!("first\r\n{long}\r\nlast END")).unwrap();
    ok(&home, &["--reindex"]);

    let search = |pattern| {
        let output = cli(
            &home,
            &["--content", pattern, "--rg", "--ext", "json", "--json"],
        );
        let hits: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            output.status.code(),
            Some(i32::from(hits.as_array().unwrap().is_empty()))
        );
        hits
    };
    let result = search(r"^BEGIN .*한글 marker.* END$|^last END$");
    let lines = result[0]["matches"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["line_number"], 2);
    assert_eq!(lines[0]["truncated"], true);
    let preview = lines[0]["text"].as_str().unwrap();
    assert!(preview.len() <= 256 << 10 && !preview.is_empty());
    assert_eq!(lines[0]["match_start"], 0);
    assert_eq!(lines[0]["match_end"], long.len());
    assert_eq!(lines[0]["byte_offset"], 7);
    assert_eq!(
        lines[1],
        json!({"line_number":3,"text":"last END","match_start":0,"match_end":8,"byte_offset":long.len() + 9})
    );
    let at = long.find("한글").unwrap();
    let marker = search(r"한글 marker\b");
    assert_eq!(
        marker[0]["matches"],
        json!([{
            "line_number":2, "text":format!("{}한글 marker {}", "x".repeat(100), "x".repeat(99)),
            "truncated":true, "match_start":at, "match_end":at + "한글 marker".len(),
            "byte_offset":at + 7, "preview_start":at - 100
        }])
    );
    assert_eq!(search(r"^한글|x$|\b한글"), json!([]));

    fs::write(path, format!("{long}\r")).unwrap();
    assert_eq!(search(r" END$")[0]["matches"][0]["line_number"], 1);
    assert_eq!(search(r" END\r$"), json!([]));
}

#[test]
fn rg_keeps_other_hits_when_a_file_becomes_unreadable() {
    use std::os::windows::fs::OpenOptionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let home = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("locked.txt"), "needle").unwrap();
    fs::write(root.join("readable.txt"), "needle").unwrap();
    let _locked = fs::File::options()
        .read(true)
        .share_mode(0)
        .open(root.join("locked.txt"))
        .unwrap();
    for sort in [false, true] {
        let mut args = vec!["needle", "--json", "--diagnostics"];
        if sort {
            args.extend(["--sort", "name"]);
        }
        let out = cli(&home, &args);
        assert_eq!(out.status.code(), Some(2));
        let hits: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["name"], "readable.txt");
        let stats: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(stats["skipped_files"], 1);
    }
}

#[test]
fn rg_streams_large_json_and_reports_only_matching_buffer_limits_per_file() {
    use std::io::Write;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let home = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    let file = root.join("large.json");
    let mut json = fs::File::create(&file).unwrap();
    json.write_all(b"{\"payload\":\"").unwrap();
    let block = vec![b'x'; 1 << 20];
    for _ in 0..17 {
        json.write_all(&block).unwrap();
    }
    let at = (17 << 20) + 12;
    json.write_all(b"needle123\"}").unwrap();
    drop(json);
    let line = &ok(&home, &["needle[0-9]+", "--json"])[0]["matches"][0];
    assert_eq!(line["text"], format!("{}needle123\"}}", "x".repeat(100)));
    assert_eq!(line["match_start"], at);
    assert_eq!(line["match_end"], at + 9);
    assert_eq!(line["byte_offset"], at);
    let hit = ok(&home, &["-o", "needle[0-9]{3}", "--json"]);
    let line = &hit[0]["matches"][0];
    assert_eq!(line["text"], "needle123");
    assert_eq!(line["byte_offset"], at);
    assert_eq!(
        ok(&home, &["-o", "-c", "needle", "--json"])[0]["match_count"],
        1
    );
    fs::write(root.join("small.txt"), "needle7").unwrap();
    for indexed in [false, true] {
        if indexed {
            ok(&home, &["--reindex", "--root", root.to_str().unwrap()]);
        }
        let out = cli(&home, &["-o", "needle[0-9]+", "--json", "--diagnostics"]);
        assert_eq!(out.status.code(), Some(2));
        let hits: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(hits[0]["matches"][0]["text"], "needle7");
        let stats: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(stats["overlong_files"], 1);
        assert_eq!(stats["skipped_files"], 1);
    }
}

#[test]
fn rg_counts_skipped_lines_and_checks_matches_split_across_chunks() {
    use serde_json::json;

    let (_temp, root, home) = fixture();
    let filler = " filler\n".repeat(8191);
    let path = root.join("chunks.txt");
    fs::write(
        &path,
        format!("{filler}Literal-boundary\r\n{filler}literal-boundary"),
    )
    .unwrap();
    ok(&home, &["--reindex"]);

    let hits = ok(
        &home,
        &["--content", "literal-boundary", "--rg", "-F", "--json"],
    );
    assert_eq!(
        hits[0]["matches"],
        json!([
            {"line_number":8192,"text":"Literal-boundary","match_start":0,"match_end":16,"byte_offset":65528},
            {"line_number":16384,"text":"literal-boundary","match_start":0,"match_end":16,"byte_offset":131074},
        ])
    );
}
