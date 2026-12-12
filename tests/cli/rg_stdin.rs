use super::support::CLI_EXE;
use std::{
    fs,
    process::Command,
    thread,
    time::{Duration, Instant},
};

#[test]
fn rg_searches_stdin_without_an_index_and_respects_explicit_paths() {
    use std::{io::Write, process::Stdio};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("data");
    fs::write(temp.path().join("file.txt"), "only on disk").unwrap();
    let pipe = |args: &[&str], input: &[u8]| {
        let mut child = Command::new(CLI_EXE)
            .current_dir(temp.path())
            .env("RSEEKLITE_HOME", &home)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    };
    let input = "before\r\n한글 foo Foo\rafter\nskip\nFOO".as_bytes();
    let matched = pipe(&["-w", "foo"], input);
    assert_eq!(matched.status.code(), Some(0), "{matched:?}");
    assert_eq!(matched.stdout, "한글 foo Foo\nFOO\n".as_bytes());
    assert_eq!(
        pipe(&["--content", "foo", "--rg", "-", "-o", "-c"], input).stdout,
        b"3\n"
    );
    assert_eq!(pipe(&["foo", "-l"], input).stdout, b"<stdin>\n");
    let json = pipe(&["-S", "Foo", "-C1", "--json", "--diagnostics"], input);
    let hits: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(hits[0]["path"], "<stdin>");
    assert_eq!(
        hits[0]["matches"],
        serde_json::json!([
            {"line_number":1,"text":"before","context":true},
            {"line_number":2,"text":"한글 foo Foo","match_start":11,"match_end":14,"byte_offset":19},
            {"line_number":3,"text":"after","context":true}
        ])
    );
    let diagnostics: serde_json::Value = serde_json::from_slice(&json.stderr).unwrap();
    assert_eq!(diagnostics["search_engine"], "stdin");
    let mut utf16 = vec![0xff, 0xfe];
    utf16.extend("한글\r\n".encode_utf16().flat_map(u16::to_le_bytes));
    assert_eq!(pipe(&["^한글$"], &utf16).stdout, "한글\n".as_bytes());
    for bytes in [input, b""] {
        let absent = pipe(&["disk", "--json"], bytes);
        assert_eq!(absent.status.code(), Some(1));
        assert_eq!(absent.stdout, b"[]\n");
    }
    let quiet = pipe(&["foo", "--quiet", "--json", "-v"], input);
    assert_eq!(quiet.status.code(), Some(0));
    assert!(quiet.stdout.is_empty());
    assert_eq!(pipe(&["-q", "missing"], input).status.code(), Some(1));
    assert_eq!(pipe(&["-q", "["], input).status.code(), Some(2));
    assert_eq!(pipe(&["foo", "-g", "["], input).status.code(), Some(2));
    assert_eq!(
        pipe(&["foo", "--sort", "bad"], input).status.code(),
        Some(2)
    );
    let count = pipe(&["foo", "--count", "--json"], input);
    let hits: serde_json::Value = serde_json::from_slice(&count.stdout).unwrap();
    assert_eq!(hits[0]["match_count"], 2);
    assert!(!home.exists());
    for args in [&["disk", "file.txt"][..], &["disk", "--folder", "."]] {
        assert_eq!(pipe(args, input).status.code(), Some(0));
    }
}

#[test]
fn rg_quiet_exits_before_the_pipe_is_closed() {
    use std::{io::Write, process::Stdio};

    let mut child = Command::new(CLI_EXE)
        .args(["-q", "^한글$"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut writer = child.stdin.take().unwrap();
    writer.write_all("한글\n".as_bytes()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            drop(writer);
            let _ = child.kill();
            let _ = child.wait();
            panic!("quiet search waited for EOF");
        }
        thread::sleep(Duration::from_millis(10));
    }
    let result = child.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert!(result.stdout.is_empty());
}
