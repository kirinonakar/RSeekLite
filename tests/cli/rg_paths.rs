use super::support::{cli, cli_in, fixture, ok};
use std::{fs, path::Path, process::Output};

#[test]
fn rg_walks_unindexed_folders_and_leaves_the_saved_index_unchanged() {
    let (temp, root, home) = fixture();
    fs::write(root.join("indexed.txt"), "needle").unwrap();
    ok(&home, &["--reindex"]);
    let source = temp.path().join("outside");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::create_dir(source.join(".git")).unwrap();
    fs::write(source.join("live.txt"), "needle").unwrap();
    fs::write(source.join("ignore.log"), "needle").unwrap();
    fs::write(source.join(".gitignore"), "*.log\n").unwrap();
    fs::write(
        source.join("nested").join("meeting.rtf"),
        br"{\rtf1 needle}",
    )
    .unwrap();
    let unindexed_home = temp.path().join("no-index");
    let find = |dir: &Path, profile: &Path, args: &[&str], engine| {
        let output = cli_in(dir, profile, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let diagnostics: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(diagnostics["search_engine"], engine);
        let files: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
        let mut names = files
            .into_iter()
            .map(|file| file["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let args = ["needle", "--json", "--diagnostics"];
    assert_eq!(
        find(&source, &unindexed_home, &args, "filesystem"),
        ["live.txt", "meeting.rtf"]
    );
    assert_eq!(
        find(&source, &home, &args, "filesystem"),
        ["live.txt", "meeting.rtf"]
    );
    assert_eq!(
        find(temp.path(), &home, &args, "filesystem"),
        ["indexed.txt", "live.txt", "meeting.rtf"]
    );
    let flags = [
        "--search",
        "ext:rtf",
        "--content",
        "needle",
        "--rg",
        "--folder",
        "..\\outside",
        "--limit",
        "1",
        "--json",
        "--diagnostics",
    ];
    assert_eq!(find(&root, &home, &flags, "filesystem"), ["meeting.rtf"]);
    assert_eq!(
        find(
            &source,
            &home,
            &["needle", "--global", "--json", "--diagnostics"],
            "sqlite"
        ),
        ["indexed.txt"]
    );
    assert!(
        !cli_in(&source, &unindexed_home, &["--status"])
            .status
            .success()
    );
    assert_eq!(
        ok(&home, &["--search", "live.txt", "--json"]),
        serde_json::json!([])
    );
}

#[test]
fn rg_applies_live_gitignore_and_a_sequence_of_globs_on_both_search_paths() {
    let (temp, root, home) = fixture();
    let no_index = temp.path().join("no-index");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join("generated")).unwrap();
    fs::create_dir_all(root.join("sub")).unwrap();
    for name in [
        "keep.txt",
        "drop.txt",
        "drop.log",
        "root-only.txt",
        "generated/under.txt",
        "sub/root-only.txt",
        "sub/keep.log",
        "sub/drop.log",
        ".git/private.txt",
    ] {
        fs::write(root.join(name), "needle").unwrap();
    }
    ok(&home, &["--reindex"]);
    // Ignore rules are read when searching, even when using the saved index.
    fs::write(
        root.join(".gitignore"),
        "*.log\n/drop.txt\n/root-only.txt\ngenerated/\n",
    )
    .unwrap();
    fs::write(root.join("sub/.gitignore"), "!keep.log\n").unwrap();
    fs::write(root.join("generated/.gitignore"), "!under.txt\n").unwrap();
    let names = |dir: &Path, profile: &Path, flags: &[&str]| {
        let output = cli_in(dir, profile, &[&["needle", "--json"][..], flags].concat());
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut names = serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout)
            .unwrap()
            .into_iter()
            .map(|file| file["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    for profile in [&home, &no_index] {
        let shorthand = cli_in(&root, profile, &["needle"]);
        assert!(
            shorthand.status.success(),
            "{}",
            String::from_utf8_lossy(&shorthand.stderr)
        );
        for args in [
            &["--content", "needle", "--rg"][..],
            &["--content", "needle", "--rg", "--folder", "."],
        ] {
            let explicit = cli_in(&root, profile, args);
            assert!(
                explicit.status.success(),
                "{}",
                String::from_utf8_lossy(&explicit.stderr)
            );
            // Parallel searches return completed file blocks in arrival order.
            let blocks = |out: &Output| {
                let mut blocks = String::from_utf8_lossy(&out.stdout)
                    .trim_end()
                    .split("\n\n")
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                blocks.sort_unstable();
                blocks
            };
            assert_eq!(blocks(&shorthand), blocks(&explicit));
        }
        let plain = String::from_utf8(shorthand.stdout).unwrap();
        assert!(plain.contains(&*root.join("keep.txt").to_string_lossy()));
        assert!(!plain.contains(&*root.join("drop.txt").to_string_lossy()));
        assert_eq!(
            names(&root, profile, &[]),
            ["keep.log", "keep.txt", "root-only.txt"]
        );
        assert_eq!(
            names(&root, profile, &["-g", "*.txt", "-g", "!drop.txt"]),
            ["keep.txt", "root-only.txt", "root-only.txt"]
        );
        assert_eq!(
            names(
                &root,
                profile,
                &["--glob", "sub/**", "-g", "!*.log", "-g", "keep.log"]
            ),
            ["keep.log", "root-only.txt"]
        );
        assert_eq!(names(&root, profile, &["-g", "!sub"]), ["keep.txt"]);
        assert_eq!(
            names(&root.join("sub"), profile, &[]),
            ["keep.log", "root-only.txt"]
        );
    }
    assert_eq!(
        names(&root.join("sub"), &home, &["--global", "-g", "sub/*.txt"]),
        ["root-only.txt"]
    );
}

#[test]
fn rg_filters_repository_and_non_repository_entries_identically_on_both_paths() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let repo = root.join("repo");
    fs::create_dir_all(repo.join(".git/info")).unwrap();
    fs::create_dir_all(repo.join(".hidden")).unwrap();
    fs::write(root.join(".gitignore"), "outside.txt\n").unwrap();
    fs::write(root.join("outside.txt"), "needle").unwrap();
    fs::write(repo.join(".gitignore"), "git.txt\n").unwrap();
    fs::write(repo.join(".git/info/exclude"), "local.txt\n").unwrap();
    fs::write(repo.join(".ignore"), "ignore.txt\n").unwrap();
    fs::write(repo.join(".rgignore"), "rg.txt\n").unwrap();
    for name in [
        "git.txt",
        "local.txt",
        "ignore.txt",
        "rg.txt",
        ".dot.txt",
        ".hidden/sub.txt",
    ] {
        fs::write(repo.join(name), "needle").unwrap();
    }
    let home = temp.path().join("data");
    let names = |flags: &[&str]| {
        let mut values = ok(
            &home,
            &[&["needle", "--ext", "txt", "--json"][..], flags].concat(),
        )
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
        values.sort_unstable();
        values
    };
    for indexed in [false, true] {
        if indexed {
            ok(&home, &["--reindex", "--root", root.to_str().unwrap()]);
        }
        assert_eq!(names(&[]), ["outside.txt"]);
        assert_eq!(names(&["--hidden"]), [".dot.txt", "outside.txt", "sub.txt"]);
        assert_eq!(
            names(&["--no-ignore"]),
            [
                "git.txt",
                "ignore.txt",
                "local.txt",
                "outside.txt",
                "rg.txt"
            ]
        );
        assert_eq!(
            names(&["--hidden", "--no-ignore", "-g", "!repo/.hidden"]),
            [
                ".dot.txt",
                "git.txt",
                "ignore.txt",
                "local.txt",
                "outside.txt",
                "rg.txt"
            ]
        );
        assert_eq!(names(&["--sort", "path"]), ["outside.txt"]);
    }
}

#[test]
fn rg_positional_paths_share_limits_and_resolve_globs_per_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let home = temp.path().join("data");
    for directory in ["src", "test cases"] {
        fs::create_dir_all(root.join(directory).join("nested")).unwrap();
    }
    for file in [
        "src/nested/z.rs",
        "test cases/nested/a.rs",
        "src/b.txt",
        "other.rs",
        "-test.txt",
    ] {
        fs::write(root.join(file), "Foo").unwrap();
    }
    let names = |args: &[&str]| {
        let mut files = ok(&home, args)
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        files.sort();
        files
    };
    for indexed in [false, true] {
        if indexed {
            ok(&home, &["--reindex", "--root", "."]);
        }
        assert_eq!(
            names(&["foo", "src/", "--json"]),
            names(&["--content", "foo", "--rg", "--folder", "src", "--json"])
        );
        assert_eq!(
            names(&[
                "-i",
                "foo",
                "src",
                "-g",
                "nested/*.rs",
                "test cases",
                "--json"
            ]),
            ["a.rs", "z.rs"]
        );
        assert_eq!(
            names(&[
                "--content",
                "foo",
                "src",
                "src/nested",
                "src",
                "--rg",
                "--json"
            ]),
            ["b.txt", "z.rs"]
        );
        assert_eq!(
            names(&["foo", "src/b.txt", "test cases", "--json"]),
            ["a.rs", "b.txt"]
        );
        assert_eq!(names(&["foo", "--json", "--", "-test.txt"]), ["-test.txt"]);
        assert_eq!(
            names(&[
                "foo",
                "test cases",
                "src",
                "--sort",
                "name",
                "--limit",
                "1",
                "--json"
            ]),
            ["a.rs"]
        );
        assert_eq!(
            names(&[
                "--search",
                "ext:rs",
                "--content",
                "Foo",
                "--rg",
                "src/nested/z.rs",
                "src/b.txt",
                "--json"
            ]),
            ["z.rs"]
        );
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("more.txt"), "Foo").unwrap();
        assert_eq!(
            names(&["foo", "src", "../outside", "--json"]),
            ["b.txt", "more.txt", "z.rs"]
        );
        assert_eq!(
            names(&["foo", "src", "../outside", "--limit", "1", "--json"]).len(),
            1
        );
        assert!(!cli(&home, &["foo", "src", "--global"]).status.success());
        assert!(!cli(&home, &["foo", "missing-folder"]).status.success());
        assert!(!cli(&home, &["--content", "foo", "src"]).status.success());
    }
}
