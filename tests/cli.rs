use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;
fn cli(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_RSeekLite"))
        .args(args)
        .arg("--data-dir")
        .arg(home)
        .output()
        .unwrap()
}
fn ok(home: &Path, args: &[&str]) -> serde_json::Value {
    let o = cli(home, args);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}
fn fixture() -> (TempDir, PathBuf, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("files");
    let home = t.path().join("data");
    fs::create_dir_all(root.join("Projects")).unwrap();
    fs::write(root.join("Projects").join("보고서 Report.PDF"), b"123456").unwrap();
    fs::write(root.join("notes.txt"), b"abc").unwrap();
    ok(&home, &["--reindex", "--root", root.to_str().unwrap()]);
    (t, root, home)
}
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
    assert!(!cli(&home, &["--search", "[", "--regex"]).status.success());
}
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
fn live_create_rename_move_delete_and_shutdown() {
    let (_t, root, home) = fixture();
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
    assert!(cli(&home, &["--quit"]).status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(30));
    }
}
