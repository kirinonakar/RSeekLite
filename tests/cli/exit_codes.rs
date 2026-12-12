use super::support::{cli, fixture, ok};
use std::fs;

#[test]
fn cli_distinguishes_invalid_regex_and_usage_errors_from_clean_misses() {
    let (_temp, _root, home) = fixture();
    for args in [
        &["["][..],
        &["--search", "[", "--regex"],
        &["--search", "regex:("],
        &["--regex", "--search", "[", "--json"],
        &["--content", "[", "--regex"],
        &["--content", "[", "--rg", "-q"],
        &["--search", "file:", "--content", "[", "--rg", "--json"],
    ] {
        let result = cli(&home, args);
        assert_eq!(result.status.code(), Some(2), "{args:?} {result:?}");
        assert!(result.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("regex parse error"),
            "{args:?} {result:?}"
        );
    }
    for args in [
        &["--unknown", "abc"][..],
        &["abc", "--unknown"],
        &["-i"],
        &["--content"],
        &["--content", "abc", "--folder", "does-not-exist"],
        &["--search", "notes", "--limit", "invalid"],
    ] {
        let result = cli(&home, args);
        assert_eq!(result.status.code(), Some(2), "{args:?} {result:?}");
        assert!(!result.stderr.is_empty());
    }
    for (command, hit) in [("--search", "^notes"), ("--content", "^a.c$")] {
        assert_eq!(
            cli(&home, &[command, hit, "--regex"]).status.code(),
            Some(0)
        );
        let miss = cli(&home, &[command, "^unmatched$", "--regex"]);
        assert_eq!(miss.status.code(), Some(1), "{miss:?}");
        assert!(miss.stdout.is_empty());
    }
    assert_eq!(cli(&home, &["--content", "["]).status.code(), Some(1));
}

#[test]
fn rg_exit_codes_and_quiet_apply_to_files_and_indexed_searches() {
    use std::os::windows::fs::OpenOptionsExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let home = temp.path().join("data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("file.txt"), "hello\n").unwrap();
    for indexed in [false, true] {
        if indexed {
            ok(&home, &["--reindex", "--root", "."]);
        }
        for (args, code) in [
            (&["-q", "hello"][..], 0),
            (
                &["--quiet", "--content", "HELLO", "--rg", "-c", "--json"],
                0,
            ),
            (&["hello", "--quiet", "--sort", "name", "-l"], 0),
            (&["-q", "hello", "-v"], 1),
            (&["hello", "-q", "--limit", "0"], 1),
            (&["missing", "--quiet", "--json"], 1),
            (&["missing"], 1),
            (&["missing", "-g", "*.md", "."], 1),
            (&["missing", "-g", "*.md"], 2),
            (&["missing", "-g", "*.md", "-q"], 2),
            (&["missing", "-g", "*.md", "--sort", "name"], 2),
            (&["--content", "missing", "--rg"], 1),
            (&["[", "-q"], 2),
            (&["--content", "[", "--rg", "--json"], 2),
            (&["hello", "--limit", "invalid"], 2),
            (&["hello", "missing.txt"], 2),
            (&["-q", "hello", "missing.txt", "file.txt"], 0),
            (&["-q", "missing", "missing.txt", "file.txt"], 2),
        ] {
            let result = cli(&home, args);
            assert_eq!(result.status.code(), Some(code), "{args:?} {result:?}");
            assert!(result.stdout.is_empty(), "{args:?} {result:?}");
            if code == 2 {
                assert!(!result.stderr.is_empty(), "{args:?}");
            }
        }
        let partial = cli(&home, &["hello", "missing.txt", "file.txt"]);
        assert_eq!(partial.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&partial.stdout).contains("1:hello"));
        let miss = cli(&home, &["missing", "--json"]);
        assert_eq!(miss.status.code(), Some(1));
        assert_eq!(miss.stdout, b"[]\n");
        let _locked = fs::File::options()
            .read(true)
            .share_mode(0)
            .open(root.join("file.txt"))
            .unwrap();
        let unreadable = cli(&home, &["hello", "-q"]);
        assert_eq!(unreadable.status.code(), Some(2), "{unreadable:?}");
        assert!(unreadable.stdout.is_empty());
        assert!(!unreadable.stderr.is_empty());
    }
    for command in ["--content", "--search"] {
        assert_eq!(
            ok(&home, &[command, "missing", "--json"]),
            serde_json::json!([])
        );
    }
    assert_eq!(
        cli(&home, &["--content", "hello", "-q"]).status.code(),
        Some(2)
    );
}
