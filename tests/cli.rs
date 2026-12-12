use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const CLI_EXE: &str = env!("CARGO_BIN_EXE_rsl");
const MCP_INITIALIZE: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#,
    "\n"
);

fn cli_in(dir: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(CLI_EXE)
        .current_dir(dir)
        .args(args)
        .arg("--data-dir")
        .arg(home)
        .output()
        .unwrap()
}
fn cli(home: &Path, args: &[&str]) -> Output {
    // Content searches default to the current directory, so run inside the fixture root.
    let root = home.parent().map(|dir| dir.join("files"));
    cli_in(
        root.as_deref()
            .filter(|root| root.is_dir())
            .unwrap_or(Path::new(".")),
        home,
        args,
    )
}
fn ok(home: &Path, args: &[&str]) -> serde_json::Value {
    let o = cli(home, args);
    let result: serde_json::Value = serde_json::from_slice(&o.stdout)
        .unwrap_or_else(|error| panic!("{args:?}: {error}, {o:?}"));
    let empty_search = result.as_array().is_some_and(Vec::is_empty);
    assert_eq!(
        o.status.code(),
        Some(i32::from(empty_search)),
        "{args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    result
}
fn payload(response: &serde_json::Value) -> serde_json::Value {
    serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap()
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
fn cli_displays_help_without_arguments() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(CLI_EXE)
            .env("RSEEKLITE_HOME", home.path())
            .args(args)
            .output()
            .unwrap()
    };
    let default = run(&[]);
    let help = run(&["--help"]);
    assert!(default.status.success() && help.status.success());
    assert!(String::from_utf8_lossy(&default.stdout).contains("Search syntax"));
    assert_eq!(default.stdout, help.stdout);
    assert!(default.stderr.is_empty());
}

#[test]
fn cmd_and_powershell_can_pipe_search_results() {
    let (_temp, root, home) = fixture();
    let bin_dir = Path::new(CLI_EXE).parent().unwrap();
    let shell = |name| {
        let mut cmd = Command::new(name);
        cmd.current_dir(bin_dir).env("RSEEKLITE_HOME", &home);
        cmd
    };
    let cmd = shell("cmd.exe")
        .args([
            "/d",
            "/c",
            r".\rsl.exe --search ext:pdf | findstr /l Report.PDF",
        ])
        .output()
        .unwrap();
    assert!(cmd.status.success(), "{:?}", cmd);
    assert!(String::from_utf8_lossy(&cmd.stdout).contains("Report.PDF"));

    let powershell = shell("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r"[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); .\rsl.exe --search ext:pdf --json | ConvertFrom-Json | ForEach-Object { $_.path }",
        ])
        .output()
        .unwrap();
    assert!(powershell.status.success(), "{:?}", powershell);
    let expected = root.join("Projects").join("보고서 Report.PDF");
    assert_eq!(
        std::str::from_utf8(&powershell.stdout).unwrap().trim_end(),
        expected.to_str().unwrap(),
    );
}

#[test]
fn cmd_redirects_all_standard_streams() {
    let (temp, _root, home) = fixture();
    let bin_dir = Path::new(CLI_EXE).parent().unwrap();
    let dir = temp.path();
    let cmd = |line| {
        Command::new("cmd.exe")
            .current_dir(bin_dir)
            .env("RSEEKLITE_HOME", &home)
            .env("RSEEKLITE_PIPE_DIR", dir)
            .args(["/d", "/c"])
            .raw_arg(line)
            .output()
            .unwrap()
    };
    for line in [
        r#".\rsl.exe --search ext:pdf --json > "%RSEEKLITE_PIPE_DIR%\results.jsonl""#,
        r#".\rsl.exe --search ext:pdf --json >> "%RSEEKLITE_PIPE_DIR%\results.jsonl""#,
    ] {
        let output = cmd(line);
        assert!(
            output.status.success() && output.stdout.is_empty(),
            "{output:?}"
        );
    }
    let results = fs::read_to_string(dir.join("results.jsonl")).unwrap();
    assert_eq!(results.lines().count(), 2);
    for line in results.lines() {
        let hits: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(hits[0]["name"], "보고서 Report.PDF");
    }

    let output = cmd(
        r#".\rsl.exe --search ext:pdf --tray > "%RSEEKLITE_PIPE_DIR%\empty.txt" 2> "%RSEEKLITE_PIPE_DIR%\stderr.txt""#,
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(fs::metadata(dir.join("empty.txt")).unwrap().len(), 0);
    assert!(
        fs::read_to_string(dir.join("stderr.txt"))
            .unwrap()
            .contains("Unknown search option")
    );
    let output = cmd(r#".\rsl.exe --search > "%RSEEKLITE_PIPE_DIR%\merged.txt" 2>&1"#);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stderr.is_empty());
    assert!(
        fs::read_to_string(dir.join("merged.txt"))
            .unwrap()
            .contains("Expected a search expression")
    );

    fs::write(dir.join("request.jsonl"), MCP_INITIALIZE).unwrap();
    let output = cmd(
        r#".\rsl.exe --mcp < "%RSEEKLITE_PIPE_DIR%\request.jsonl" > "%RSEEKLITE_PIPE_DIR%\response.jsonl""#,
    );
    assert!(output.status.success(), "{output:?}");
    let response: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("response.jsonl")).unwrap()).unwrap();
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
}

#[test]
fn powershell_redirects_standard_output_and_errors() {
    let (temp, _root, home) = fixture();
    let bin_dir = Path::new(CLI_EXE).parent().unwrap();
    fs::write(temp.path().join("request.jsonl"), MCP_INITIALIZE).unwrap();
    let script = r#"
        $ErrorActionPreference = 'Stop'
        [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
        $results = Join-Path $env:RSEEKLITE_PIPE_DIR 'ps-results.jsonl'
        $stderr = Join-Path $env:RSEEKLITE_PIPE_DIR 'ps-stderr.txt'
        $merged = Join-Path $env:RSEEKLITE_PIPE_DIR 'ps-merged.txt'
        .\rsl.exe --search ext:pdf --json > $results
        if ($LASTEXITCODE -ne 0) { throw 'Writing results failed' }
        .\rsl.exe --search ext:pdf --json >> $results
        if ($LASTEXITCODE -ne 0) { throw 'Appending results failed' }
        $ErrorActionPreference = 'Continue'
        $stdout = .\rsl.exe --search ext:pdf --tray 2> $stderr
        if ($LASTEXITCODE -ne 2 -or $stdout -or !(Select-String -Quiet -LiteralPath $stderr -Pattern 'Unknown search option')) {
            throw 'Redirecting stderr failed'
        }
        .\rsl.exe --search 2>&1 > $merged
        if ($LASTEXITCODE -ne 2 -or !(Select-String -Quiet -LiteralPath $merged -Pattern 'Expected a search expression')) {
            throw 'Merging stderr failed'
        }
        .\rsl.exe --search '[' --regex 2> $stderr
        if ($LASTEXITCODE -ne 2 -or !(Select-String -Quiet -LiteralPath $stderr -Pattern 'regex parse error')) {
            throw 'Invalid regex must report an error'
        }
        .\rsl.exe --search '^no-such-file$' --regex
        if ($LASTEXITCODE -ne 1) { throw 'Expected a clean miss' }
        $reply = Get-Content -LiteralPath (Join-Path $env:RSEEKLITE_PIPE_DIR 'request.jsonl') | .\rsl.exe --mcp | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0 -or $reply.id -ne 1 -or $reply.result.protocolVersion -ne '2025-11-25') {
            throw 'Piping stdin failed'
        }
        Get-Content -LiteralPath $results | ForEach-Object { ($_ | ConvertFrom-Json).name }
    "#;
    for shell in ["powershell.exe", "pwsh.exe"] {
        let output = Command::new(shell)
            .current_dir(bin_dir)
            .env("RSEEKLITE_HOME", &home)
            .env("RSEEKLITE_PIPE_DIR", temp.path())
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output();
        let output = match output {
            Err(err) if shell == "pwsh.exe" && err.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            result => result.unwrap(),
        };
        assert!(output.status.success(), "{shell}: {output:?}");
        let names: Vec<_> = std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .collect();
        assert_eq!(names, ["보고서 Report.PDF", "보고서 Report.PDF"], "{shell}");
    }
}

#[test]
fn stopping_cli_terminates_its_stdio_worker() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        process::Stdio,
        sync::mpsc,
    };

    let (_temp, _root, home) = fixture();
    let mut child = Command::new(CLI_EXE)
        .args(["--mcp", "--data-dir"])
        .arg(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(MCP_INITIALIZE.as_bytes()).unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let (send, receive) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        send.send(line).unwrap();
        let mut remaining = String::new();
        output.read_to_string(&mut remaining).unwrap();
        send.send(remaining).unwrap();
    });
    let initialized = receive.recv_timeout(Duration::from_secs(5));
    let _ = child.kill();
    child.wait().unwrap();
    // Keep stdin open until the read completes so EOF requires the worker to exit.
    let remaining = receive.recv_timeout(Duration::from_secs(5));
    drop(input);
    reader.join().unwrap();
    let reply: serde_json::Value = serde_json::from_str(&initialized.unwrap()).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(remaining.unwrap(), "");
}

#[test]
fn cli_and_mcp_scope_all_branches_to_the_same_directory() {
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        process::Stdio,
    };

    let (_fixture, root, home) = fixture();
    let scope = root.join("Projects");
    fs::write(scope.join("later.txt"), b"cursor text").unwrap();
    fs::write(
        scope.join("inside.txt"),
        b"unique body and cursor text\r\nSecond line",
    )
    .unwrap();
    fs::create_dir(root.join("Projects-old")).unwrap();
    fs::write(
        root.join("Projects-old").join("outside.txt"),
        b"unique body",
    )
    .unwrap();
    let documents = root.join("Documents");
    fs::create_dir(&documents).unwrap();
    fs::write(documents.join("notes.txt"), "Quarterly revenue").unwrap();
    write_docx(&documents.join("report.docx"), "Quarterly revenue");
    text_pdf().save(documents.join("summary.pdf")).unwrap();
    ok(&home, &["--reindex"]);
    let compact_with_cache = || {
        let compact = ok(&home, &["--compact-index"]);
        let db = Path::new(compact["database"].as_str().unwrap());
        let prefix = format!("{}.search-v5-", db.file_name().unwrap().to_str().unwrap());
        let caches = fs::read_dir(db.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&prefix)
            })
            .collect::<Vec<_>>();
        assert!(!caches.is_empty());
        caches
    };
    compact_with_cache();

    let diagnostics = cli(&home, &["--search", "inside", "--diagnostics", "--json"]);
    assert!(diagnostics.status.success());
    let info: Value = serde_json::from_slice(&diagnostics.stderr).unwrap();
    assert_eq!(info["search_engine"], "mmap");
    assert!(info["first_match_ms"].as_f64().unwrap() <= info["elapsed_ms"].as_f64().unwrap());
    assert_eq!(info["timed_out_files"], 0);
    assert!(
        serde_json::from_slice::<Value>(&diagnostics.stdout)
            .unwrap()
            .is_array()
    );
    let query = "ext:txt OR ext:pdf";
    let expected = ok(
        &home,
        &[
            "--search",
            query,
            "--folder",
            scope.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(expected.as_array().unwrap().len(), 3);
    let body = ok(
        &home,
        &[
            "--content",
            "unique body",
            "--folder",
            scope.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["name"], "inside.txt");

    let mut process = Command::new(env!("CARGO_BIN_EXE_RSeekLite"))
        .args(["--mcp", "--data-dir"])
        .arg(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = process.stdin.take().unwrap();
    let mut output = BufReader::new(process.stdout.take().unwrap());
    let mut request = |method: &str, params: Value| -> Value {
        // Reuse the id only after reading the previous response.
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
        )
        .unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], 1);
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    };
    request("initialize", json!({"protocolVersion":"2025-11-25"}));
    let tool_list = request("tools/list", json!({}));
    let tools = tool_list["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .all(|tool| tool["outputSchema"]["type"] == "object")
    );
    assert!(tools.iter().any(|tool| tool["name"] == "close_search"));
    let content_tool = tool_list["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "search_content")
        .unwrap();
    assert_eq!(
        content_tool["inputSchema"]["properties"]["types"]["default"],
        "all"
    );
    let quick = request(
        "tools/call",
        json!({"name":"search_content","arguments":{
            "folder":scope,"text":"cursor text","paginate":true,"as_completed":true,"limit":1,"rg":true
        }}),
    );
    let quick_page = payload(&quick);
    assert_eq!(quick["structuredContent"], quick_page);
    assert!(quick_page["next_offset"].is_null());
    assert_eq!(quick_page["results"].as_array().unwrap().len(), 1);
    let quick_cursor = quick_page["next_cursor"].as_str().unwrap();
    for expected in [true, false] {
        let result = request(
            "tools/call",
            json!({"name":"close_search","arguments":{"cursor":quick_cursor}}),
        );
        assert_eq!(result["structuredContent"], json!({"closed":expected}));
    }
    let expired = request(
        "tools/call",
        json!({"name":"search_content","arguments":{"cursor":quick_cursor}}),
    );
    assert_eq!(expired["isError"], true);
    let invalid = request(
        "tools/call",
        json!({"name":"search_content","arguments":{
            "folder":scope,"text":"cursor text","as_completed":true,"offset":1
        }}),
    );
    assert_eq!(invalid["isError"], true);
    let all_names = ["notes.txt", "report.docx", "summary.pdf"];
    for (preset, rg, expected) in [
        (None, false, all_names.as_slice()),
        (None, true, all_names.as_slice()),
        (Some("all"), false, all_names.as_slice()),
        (Some("text"), false, &["notes.txt"]),
        (Some("office"), false, &["report.docx"]),
        (Some("pdf"), false, &["summary.pdf"]),
    ] {
        let mut arguments = json!({
            "folder": documents,
            "text": if rg { "^Quarterly revenue$" } else { "Quarterly revenue" },
            "rg": rg,
            "sort": "name"
        });
        if let Some(preset) = preset {
            arguments["types"] = json!(preset);
        }
        let response = request(
            "tools/call",
            json!({"name":"search_content","arguments":arguments}),
        );
        assert_eq!(response["isError"], false, "{response}");
        let data = payload(&response);
        assert_eq!(response["structuredContent"], data);
        assert_eq!(data["timed_out_files"], 0);
        assert_eq!(data["search_engine"], "sqlite");
        let names = data["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, expected, "types={preset:?}, rg={rg}");
    }
    for offset in 0..3 {
        let page = request(
            "tools/call",
            json!({"name":"search_files","arguments":{
                "folder":scope,"query":query,"limit":1,"offset":offset
            }}),
        );
        let data = payload(&page);
        assert_eq!(
            data["results"],
            json!([expected[offset]])
        );
        assert_eq!(
            data["next_offset"],
            json!((offset < 2).then_some(offset + 1))
        );
    }
    let content = request(
        "tools/call",
        json!({"name":"search_content","arguments":{
            "folder":scope,"text":"unique body"
        }}),
    );
    assert_eq!(payload(&content)["results"], body);
    let rg = payload(&request(
        "tools/call",
        json!({"name":"search_content","arguments":{
            "folder":scope,"text":"cursor text$|^second","rg":true,"case_sensitive":false
        }}),
    ));
    assert_eq!(
        rg["results"][0]["matches"],
        json!([
            {"line_number":1,"text":"unique body and cursor text","match_start":16,"match_end":27,"byte_offset":16},
            {"line_number":2,"text":"Second line","match_start":0,"match_end":6,"byte_offset":29}
        ])
    );
    let rg_page = payload(&request(
        "tools/call",
        json!({"name":"search_content","arguments":{
            "folder":scope,"text":"cursor text$|^second","rg":true,"case_sensitive":false,
            "paginate":true,"limit":1
        }}),
    ));
    assert_eq!(rg_page["results"][0], rg["results"][0]);
    let rg_next = payload(&request(
        "tools/call",
        json!({"name":"search_content","arguments":{"cursor":rg_page["next_cursor"],"limit":1}}),
    ));
    assert_eq!(rg_next["results"][0], rg["results"][1]);
    let first = payload(&request(
        "tools/call",
        json!({"name":"search_content","arguments":{
            "folder":scope,"text":"cursor text","paginate":true,"limit":1
        }}),
    ));
    assert_eq!(first["results"][0]["name"], "inside.txt");
    let cursor = first["next_cursor"].as_str().unwrap();

    // Publish a fresh generation with no saved mapping while the previous
    // generation is still cached by MCP.
    for cache in compact_with_cache() {
        fs::remove_file(cache).unwrap();
    }
    fs::remove_file(scope.join("later.txt")).unwrap();
    let second = payload(&request(
        "tools/call",
        json!({"name":"search_content","arguments":{"cursor":cursor,"limit":1}}),
    ));
    assert_eq!(second["results"][0]["name"], "later.txt");
    assert_eq!(second["index_generation"], first["index_generation"]);
    assert_eq!(second["index_revision"], first["index_revision"]);
    assert!(second["next_cursor"].is_null());
    let fallback = request(
        "tools/call",
        json!({"name":"search_files","arguments":{
            "folder":scope,"query":query
        }}),
    );
    let fallback_data = payload(&fallback);
    assert_eq!(fallback_data["search_engine"], "sqlite");
    assert_eq!(fallback_data["results"], expected);
    assert_ne!(fallback_data["index_generation"], first["index_generation"]);
    let contents = request(
        "tools/call",
        json!({"name":"search_files","arguments":{"folder":scope}}),
    );
    assert_eq!(payload(&contents)["results"], expected);
    let invalid = request(
        "tools/call",
        json!({"name":"search_files","arguments":{"folder":"Projects"}}),
    );
    assert_eq!(invalid["isError"], true);
    let long = format!("MARK {}", "한".repeat(2000));
    fs::write(
        scope.join("inside.txt"),
        format!("{long}\n{}", "MARK more\n".repeat(105)),
    )
    .unwrap();
    let capped = payload(&request(
        "tools/call",
        json!({"name":"search_content","arguments":{
            "folder":scope,"text":"^MARK","rg":true
        }}),
    ));
    let rg_capped = capped["results"][0].clone();
    let lines = rg_capped["matches"].as_array().unwrap();
    assert_eq!(lines.len(), 100);
    assert_eq!(lines[0]["truncated"], true);
    assert!(long.starts_with(lines[0]["text"].as_str().unwrap()));
    assert_eq!(rg_capped["matches_truncated"], true);
    let prefix = "가".repeat(2000);
    fs::write(scope.join("inside.txt"), format!("{prefix}MARK")).unwrap();
    let tail = payload(&request(
        "tools/call",
        json!({"name":"search_content","arguments":{
            "folder":scope,"text":"MARK$","rg":true
        }}),
    ));
    let line = &tail["results"][0]["matches"][0];
    assert_eq!(line["text"], format!("{}MARK", "가".repeat(100)));
    assert_eq!(line["preview_start"], 5700);
    assert_eq!(line["byte_offset"], 6000);
    drop(input);
    assert!(process.wait().unwrap().success());
}

#[test]
fn cloud_content_needs_a_folder_or_keyword_and_skips_offline_files() {
    use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW};

    let (_temp, root, home) = fixture();
    let cloud = root.join("Cloud");
    fs::create_dir(&cloud).unwrap();
    fs::write(root.join("local.txt"), "cloud fixture phrase").unwrap();
    fs::write(cloud.join("report.txt"), "cloud fixture phrase").unwrap();
    let offline = cloud.join("remote.txt");
    fs::write(&offline, "cloud fixture phrase").unwrap();
    let stale = root.join("stale-local.txt");
    fs::write(&stale, "cloud fixture phrase").unwrap();
    let make_offline = |path: &Path| {
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        assert_ne!(
            unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_OFFLINE) },
            0
        );
    };
    make_offline(&offline);
    ok(&home, &["--reindex"]);
    make_offline(&stale);
    let names = |args: &[&str]| {
        let output = Command::new(CLI_EXE)
            .current_dir(&root)
            .env("OneDrive", &cloud)
            .args(args)
            .args(["--json", "--data-dir"])
            .arg(&home)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let hits: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
        hits.into_iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&["--content", "cloud fixture phrase"]), ["local.txt"]);
    assert_eq!(
        names(&[
            "--content",
            "cloud fixture phrase",
            "--folder",
            root.to_str().unwrap()
        ]),
        ["local.txt", "report.txt"]
    );
    assert_eq!(
        names(&[
            "--content",
            "cloud fixture phrase",
            "--folder",
            cloud.to_str().unwrap()
        ]),
        ["report.txt"]
    );
    for query in ["content:\"cloud fixture phrase\" report", "report"] {
        assert_eq!(
            names(&["--search", query, "--content", "cloud fixture phrase"]),
            ["report.txt"]
        );
    }
    assert_eq!(
        names(&["--search", "content:\"cloud fixture phrase\" report"]),
        ["report.txt"]
    );
    assert_eq!(
        names(&[
            "--search",
            "report OR ext:txt",
            "--content",
            "cloud fixture phrase"
        ]),
        ["local.txt"]
    );
    assert_ne!(
        fs::symlink_metadata(offline).unwrap().file_attributes() & FILE_ATTRIBUTE_OFFLINE,
        0
    );
}

#[test]
fn content_search_defaults_to_the_current_directory() {
    let (_temp, root, home) = fixture();
    let nested = root.join("Projects");
    fs::write(root.join("top.txt"), "scoped phrase").unwrap();
    fs::write(nested.join("deep.txt"), "scoped phrase").unwrap();
    ok(&home, &["--reindex"]);
    let names = |dir: &Path, args: &[&str]| {
        let output = cli_in(dir, &home, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut names = serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout)
            .unwrap()
            .into_iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let content = ["--content", "scoped phrase", "--json"];
    assert_eq!(names(&nested, &content), ["deep.txt"]);
    assert_eq!(names(&root, &content), ["deep.txt", "top.txt"]);
    let mut widened = content.to_vec();
    widened.extend(["--folder", root.to_str().unwrap()]);
    assert_eq!(names(&nested, &widened), ["deep.txt", "top.txt"]);
    let mut whole = content.to_vec();
    whole.push("--global");
    assert_eq!(names(&nested, &whole), ["deep.txt", "top.txt"]);
    let mut conflict = whole.clone();
    conflict.extend(["--folder", root.to_str().unwrap()]);
    assert!(!cli_in(&nested, &home, &conflict).status.success());
}

#[test]
fn mcp_allow_root_bounds_search_and_status_even_with_an_indexed_junction() {
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        process::Stdio,
    };

    let (_temp, root, home) = fixture();
    let allowed = root.join("Projects");
    let outside = root.join("Projects-old");
    let stale = allowed.join("stale");
    fs::create_dir(&outside).unwrap();
    fs::create_dir(&stale).unwrap();
    fs::write(allowed.join("inside.txt"), "boundary phrase").unwrap();
    fs::write(outside.join("inside.txt"), "boundary phrase").unwrap();
    fs::write(outside.join("a-inside.txt"), "boundary phrase").unwrap();
    fs::write(outside.join("list.txt"), "inside.txt").unwrap();
    fs::write(stale.join("list.txt"), "inside.txt").unwrap();
    fs::write(stale.join("a-inside.txt"), "boundary phrase").unwrap();
    ok(&home, &["--reindex"]);
    let compact = ok(&home, &["--compact-index"]);
    let database = Path::new(compact["database"].as_str().unwrap());
    assert!(
        fs::read_dir(database.parent().unwrap())
            .unwrap()
            .any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".db.search-v")
            })
    );
    fs::remove_file(stale.join("list.txt")).unwrap();
    fs::remove_file(stale.join("a-inside.txt")).unwrap();
    fs::remove_dir(&stale).unwrap();
    let junction = Command::new("cmd.exe")
        .env("RSEEK_TEST_JUNCTION", &stale)
        .env("RSEEK_TEST_OUTSIDE", &outside)
        .args(["/d", "/c"])
        .raw_arg(r#"mklink /J "%RSEEK_TEST_JUNCTION%" "%RSEEK_TEST_OUTSIDE%""#)
        .output()
        .unwrap();
    assert!(junction.status.success(), "{junction:?}");
    let lock = fs::File::create(home.join("tray.lock")).unwrap();
    let mut process = Command::new(CLI_EXE)
        .args(["--mcp", "--allow-root"])
        .arg(&allowed)
        .arg("--data-dir")
        .arg(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = process.stdin.take().unwrap();
    let mut output = BufReader::new(process.stdout.take().unwrap());
    input.write_all(MCP_INITIALIZE.as_bytes()).unwrap();
    output.read_line(&mut String::new()).unwrap();
    let mut call = |name: &str, args: Value| {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":name,"arguments":args}})
        )
        .unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].clone()
    };

    let status = payload(&call("index_status", json!({})));
    assert_eq!(status["roots"], json!([allowed]));
    assert_eq!(status["host_running"], false);
    assert_eq!(status["engine"], "Stopped");
    assert_eq!(status["ready"], false);
    assert_eq!(status["index_available"], true);
    chrono::DateTime::parse_from_rfc3339(status["last_updated"].as_str().unwrap()).unwrap();
    lock.try_lock().unwrap();
    let running = payload(&call("index_status", json!({})));
    assert_eq!(running["host_running"], true);
    assert_eq!(running["ready"], true);
    drop(lock);
    assert_eq!(
        payload(&call("index_status", json!({})))["host_running"],
        false
    );

    let has_only_inside = |reply: Value| {
        let data = payload(&reply);
        let results = data["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "{reply}");
        assert_eq!(results[0]["path"], json!(allowed.join("inside.txt")));
    };
    has_only_inside(call("search_files", json!({"query":"ext:txt OR list"})));
    for paginate in [false, true] {
        let result = call(
            "search_files",
            json!({"query":"inside","sort":"name","limit":1,"paginate":paginate}),
        );
        has_only_inside(result);
    }
    has_only_inside(call(
        "search_files",
        json!({"query":"inside","folder":allowed,"sort":"path","limit":1}),
    ));
    has_only_inside(call(
        "search_content",
        json!({"text":"boundary phrase","paginate":true}),
    ));
    has_only_inside(call(
        "search_files",
        json!({"query":"content:\"boundary phrase\""}),
    ));
    assert_eq!(
        payload(&call("search_files", json!({"query":"dupe:stem inside.txt"})))["results"],
        json!([])
    );
    for folder in [
        outside.clone(),
        allowed.join(r"..\Projects-old"),
        stale.clone(),
    ] {
        assert_eq!(
            call(
                "search_content",
                json!({"folder":folder, "text":"boundary phrase"})
            )["isError"],
            true
        );
    }
    for list in [outside.join("list.txt"), stale.join("list.txt")] {
        let query = format!("filelistfile:\"{}\"", list.display());
        assert_eq!(
            call("search_files", json!({"query":query}))["isError"],
            true
        );
    }
    drop(input);
    assert!(process.wait().unwrap().success());
    fs::remove_dir(stale).unwrap();
}

#[test]
fn mcp_rg_defaults_to_case_insensitive_and_supports_fixed_strings() {
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        process::Stdio,
    };

    let (_temp, root, home) = fixture();
    fs::write(root.join("literal.txt"), "a.b\naxb\nERROR 42\n").unwrap();
    ok(&home, &["--reindex"]);
    let mut process = Command::new(CLI_EXE)
        .args(["--mcp", "--data-dir"])
        .arg(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = process.stdin.take().unwrap();
    let mut output = BufReader::new(process.stdout.take().unwrap());
    input.write_all(MCP_INITIALIZE.as_bytes()).unwrap();
    output.read_line(&mut String::new()).unwrap();
    let mut call = |arguments: Value| {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"search_content","arguments":arguments}})
        )
        .unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        payload(&serde_json::from_str::<Value>(&line).unwrap()["result"])
    };
    let matches = |reply: Value| {
        reply["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["name"] == "literal.txt")
            .map(|hit| hit["matches"].clone())
            .unwrap()
    };
    assert_eq!(
        matches(call(json!({"text":"^error 42$","rg":true}))),
        json!([{"line_number":3,"text":"ERROR 42","match_start":0,"match_end":8,"byte_offset":8}])
    );
    assert_eq!(
        matches(call(json!({"text":"a.b","rg":true}))),
        json!([
            {"line_number":1,"text":"a.b","match_start":0,"match_end":3,"byte_offset":0},
            {"line_number":2,"text":"axb","match_start":0,"match_end":3,"byte_offset":4}
        ])
    );
    assert_eq!(
        matches(call(json!({"text":"a.b","rg":true,"fixed":true}))),
        json!([{"line_number":1,"text":"a.b","match_start":0,"match_end":3,"byte_offset":0}])
    );
    assert!(
        call(json!({"text":"error 42","rg":true,"fixed":true,"case_sensitive":true}))["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|hit| hit["name"] != "literal.txt")
    );
    drop(input);
    assert!(process.wait().unwrap().success());
}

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
fn rg_fixed_strings_searches_literally() {
    use serde_json::json;

    let (_temp, root, home) = fixture();
    fs::write(root.join("literal.txt"), "a.b\naxb\nERROR 42\n").unwrap();
    ok(&home, &["--reindex"]);
    let hit = |args: &[&str]| {
        ok(&home, args)
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["name"] == "literal.txt")
            .cloned()
    };
    let regex = hit(&["--content", "a.b", "--rg", "--json"]).unwrap();
    assert_eq!(
        regex["matches"],
        json!([
            {"line_number":1,"text":"a.b","match_start":0,"match_end":3,"byte_offset":0},
            {"line_number":2,"text":"axb","match_start":0,"match_end":3,"byte_offset":4}
        ])
    );
    let fixed = hit(&["--content", "a.b", "--rg", "-F", "--json"]).unwrap();
    assert_eq!(
        fixed["matches"],
        json!([{"line_number":1,"text":"a.b","match_start":0,"match_end":3,"byte_offset":0}])
    );
    let long = hit(&["--content", "error 42", "--rg", "--fixed-strings", "--json"]).unwrap();
    assert_eq!(
        long["matches"],
        json!([{"line_number":3,"text":"ERROR 42","match_start":0,"match_end":8,"byte_offset":8}])
    );
    let miss = cli(
        &home,
        &["--content", "error 42", "--rg", "-F", "--case", "--json"],
    );
    assert_eq!(miss.status.code(), Some(1));
    assert_eq!(miss.stdout, b"[]\n");
    let bracket = cli(&home, &["--content", "[", "--rg", "-F", "--json"]);
    assert_eq!(bracket.status.code(), Some(1));
    assert_eq!(String::from_utf8(bracket.stdout).unwrap().trim(), "[]");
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

#[test]
fn rg_smart_case_uses_pattern_literals_and_the_last_case_flag() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("files");
    let home = temp.path().join("data");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/case.txt"),
        "fooA\nFooA\nFOOA\nfooa\nÄbc\näbc\n",
    )
    .unwrap();
    let lines = |args: &[&str]| {
        let hits = ok(&home, &[args, &["src", "--json"]].concat());
        hits[0]["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["line_number"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    for indexed in [false, true] {
        if indexed {
            ok(&home, &["--reindex", "--root", "."]);
        }
        assert_eq!(lines(&["Foo"]), [1, 2, 3, 4]);
        assert_eq!(lines(&["-s", "foo"]), [1, 4]);
        assert_eq!(lines(&["Foo", "--case-sensitive"]), [2]);
        assert_eq!(lines(&["-S", "Foo"]), [2]);
        assert_eq!(lines(&["foo", "--smart-case"]), [1, 2, 3, 4]);
        assert_eq!(lines(&["-s", "foo", "-S", "-F"]), [1, 2, 3, 4]);
        assert_eq!(lines(&["-S", "Foo", "-i"]), [1, 2, 3, 4]);
        assert_eq!(lines(&["-i", "Foo", "-s"]), [2]);
        assert_eq!(lines(&["äbc", "-F", "-S"]), [5, 6]);
        assert_eq!(lines(&["Äbc", "-S", "-F"]), [5]);
        assert_eq!(lines(&[r"foo\D", "-S"]), [1, 2, 3, 4]);
        assert_eq!(lines(&[r"foo\pL", "-S"]), [1, 2, 3, 4]);
        assert_eq!(lines(&["foo[A-Z]", "-S"]), [1]);
        assert_eq!(lines(&[r"foo\x41", "-S"]), [1]);
    }
}

#[test]
fn rg_defaults_to_the_same_case_rules_as_content_search() {
    let (_temp, root, home) = fixture();
    fs::write(root.join("case.txt"), "Samsung\nsamsung\nSAMSUNG\n").unwrap();
    ok(&home, &["--reindex"]);
    let names = |args: &[&str]| {
        let mut names = ok(&home, args)
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let plain = names(&["--content", "samsung", "--json"]);
    assert_eq!(plain, ["case.txt"]);
    assert_eq!(names(&["--content", "samsung", "--rg", "--json"]), plain);
    let sensitive = ok(&home, &["--content", "samsung", "--rg", "--case", "--json"]);
    assert_eq!(sensitive[0]["matches"].as_array().unwrap().len(), 1);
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
    assert_eq!(lines[1], json!({"line_number":3,"text":"last END","match_start":0,"match_end":8,"byte_offset":long.len() + 9}));
    let at = long.find("한글").unwrap();
    let marker = search(r"한글 marker\b");
    assert_eq!(marker[0]["matches"], json!([{
        "line_number":2, "text":format!("{}한글 marker {}", "x".repeat(100), "x".repeat(99)),
        "truncated":true, "match_start":at, "match_end":at + "한글 marker".len(),
        "byte_offset":at + 7, "preview_start":at - 100
    }]));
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
    assert_eq!(ok(&home, &["-o", "-c", "needle", "--json"])[0]["match_count"], 1);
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
    fs::write(&path, format!("{filler}Literal-boundary\r\n{filler}literal-boundary")).unwrap();
    ok(&home, &["--reindex"]);

    let hits = ok(&home, &["--content", "literal-boundary", "--rg", "-F", "--json"]);
    assert_eq!(
        hits[0]["matches"],
        json!([
            {"line_number":8192,"text":"Literal-boundary","match_start":0,"match_end":16,"byte_offset":65528},
            {"line_number":16384,"text":"literal-boundary","match_start":0,"match_end":16,"byte_offset":131074},
        ])
    );
}

#[test]
fn searches_cp949_after_ascii_across_read_boundaries() {
    let (_temp, root, home) = fixture();
    let korean = "한글 인코딩 문서 검색입니다. 뷁";
    let (cp949, _, errors) = encoding_rs::EUC_KR.encode(korean);
    assert!(!errors);
    for (offset, ext, encoded) in [
        (60_000, "txt", cp949.as_ref()),
        (65_535, "txt", cp949.as_ref()),
        (65_536, "txt", cp949.as_ref()),
        (131_071, "unknown", cp949.as_ref()),
        (196_608, "txt", cp949.as_ref()),
        (131_071, "log", korean.as_bytes()),
    ] {
        let prefix = b"start\n";
        let label = b"marker ";
        let mut bytes = prefix.to_vec();
        bytes.resize(offset - label.len() - 1, b'x');
        bytes.push(b'\n');
        bytes.extend_from_slice(label);
        bytes.extend_from_slice(encoded);
        bytes.extend_from_slice(b"\r\nend\n");
        fs::write(root.join(format!("{offset}.{ext}")), bytes).unwrap();
    }
    let dense_line = [cp949.as_ref(), b"\n"].concat();
    let path = root.join("dense.txt");
    fs::write(&path, dense_line.repeat(3500)).unwrap();
    ok(&home, &["--reindex"]);

    let dense = ok(&home, &["--content", korean, "--ext", "txt", "--json"]);
    assert!(
        dense
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["name"] == "dense.txt")
    );
    let needle = format!("marker {korean}");
    let files = ok(&home, &["--content", &needle, "--json"]);
    assert_eq!(files.as_array().unwrap().len(), 6);
    let files = ok(&home, &["--content", &needle, "--rg", "--json"]);
    let files = files.as_array().unwrap();
    assert_eq!(files.len(), 6);
    for file in files {
        assert_eq!(file["matches"][0]["line_number"], 3);
        assert_eq!(file["matches"][0]["text"], needle);
    }
}

#[test]
fn searches_chinese_legacy_encodings_and_windows_shift_jis() {
    use encoding_rs::{BIG5, GB18030, GBK, SHIFT_JIS};

    let (_temp, root, home) = fixture();
    let cases = [
        (
            "big5.txt",
            BIG5,
            "天空飄著白雲，海風從遠方送來潮水的聲音。",
            0,
        ),
        ("gbk.txt", GBK, "明天下午请把这份报告交给学校的老师。", 0),
        ("gb18030.txt", GB18030, "𠀀😀", 65_535),
        (
            "shift-jis.txt",
            SHIFT_JIS,
            "日本語のテキストです。今日は漢1ｶ2を検索します。",
            0,
        ),
    ];
    for (file, encoding, text, offset) in cases {
        let (encoded, _, errors) = encoding.encode(text);
        assert!(!errors);
        let mut bytes = vec![b'\n'; offset];
        bytes.extend_from_slice(&encoded);
        fs::write(root.join(file), bytes).unwrap();
    }
    fs::write(
        root.join("cp932.html"),
        b"<meta charset=windows-31j>\n\xa0\xfd\xfe\xff\x82",
    )
    .unwrap();
    ok(&home, &["--reindex"]);

    for (file, text) in cases
        .into_iter()
        .map(|(file, _, text, _)| (file, text))
        .chain([("cp932.html", "\u{f8f0}\u{f8f1}\u{f8f2}\u{f8f3}\u{fffd}")])
    {
        let hits = ok(&home, &["--content", text, "--rg", "-F", "--json"]);
        assert_eq!(hits.as_array().unwrap().len(), 1, "{file}: {hits}");
        assert_eq!(hits[0]["name"], file);
        assert_eq!(hits[0]["matches"][0]["text"], text);
    }
}

#[test]
fn content_previews_split_cr_lf_and_crlf_at_read_boundaries() {
    use serde_json::json;

    let (_temp, root, home) = fixture();
    let chinese = "搜索第一行\r其他内容\r搜索第三行\r搜索第四行\r";
    let (encoded, _, errors) = encoding_rs::GBK.encode(chinese);
    assert!(!errors);
    fs::write(root.join("cr.txt"), encoded).unwrap();

    let mut mixed = vec![b'x'; 65_535];
    mixed.extend_from_slice("\r\n搜索第二行\r\r\n搜索第四行\n搜索第五行".as_bytes());
    fs::write(root.join("mixed.txt"), mixed).unwrap();
    ok(&home, &["--reindex"]);

    let hits = ok(&home, &["--content", "^搜索.*$", "--rg", "--json"]);
    let hits = hits.as_array().unwrap();
    assert_eq!(hits.len(), 2);
    for (file, matches) in [
        (
            "cr.txt",
            json!([
                {"line_number": 1, "text": "搜索第一行","match_start":0,"match_end":15,"byte_offset":0},
                {"line_number": 3, "text": "搜索第三行","match_start":0,"match_end":15,"byte_offset":29},
                {"line_number": 4, "text": "搜索第四行","match_start":0,"match_end":15,"byte_offset":45},
            ]),
        ),
        (
            "mixed.txt",
            json!([
                {"line_number": 2, "text": "搜索第二行","match_start":0,"match_end":15,"byte_offset":65537},
                {"line_number": 4, "text": "搜索第四行","match_start":0,"match_end":15,"byte_offset":65555},
                {"line_number": 5, "text": "搜索第五行","match_start":0,"match_end":15,"byte_offset":65571},
            ]),
        ),
    ] {
        let hit = hits.iter().find(|hit| hit["name"] == file).unwrap();
        assert_eq!(hit["matches"], matches, "{file}");
    }
}

#[test]
fn searches_rtf_and_probes_unknown_extensions_without_searching_binaries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    let home = dir.path().join("data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("plain.unusual"), "unique phrase").unwrap();
    fs::write(root.join("extensionless"), "another unique phrase").unwrap();
    let mut unicode = vec![0xff, 0xfe];
    unicode.extend("unique phrase".encode_utf16().flat_map(u16::to_le_bytes));
    fs::write(root.join("unicode.mystery"), unicode).unwrap();
    fs::write(root.join("fake.exe"), b"unique phrase").unwrap();
    fs::write(
        root.join("binary.unknown"),
        b"\x89PNG\r\n\x1a\nunique phrase",
    )
    .unwrap();
    fs::write(
        root.join("control.blob"),
        b"\x01\x02\x03\x04\x05unique phrase",
    )
    .unwrap();
    fs::write(root.join("office.rtf"), br"{\rtf1\ansi\ansicpg949{\info{\title hidden metadata}}unique \b phrase\b0\par \'c7\'d1\'b1\'db \u55357?\u56832?}").unwrap();
    ok(&home, &["--reindex", "--root", root.to_str().unwrap()]);
    let names = |query, types| {
        let result = ok(&home, &["--content", query, "--types", types, "--json"]);
        let mut names = result
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    assert_eq!(
        names("unique phrase", "text"),
        ["extensionless", "plain.unusual", "unicode.mystery"]
    );
    assert_eq!(
        names("unique phrase", "all"),
        [
            "extensionless",
            "office.rtf",
            "plain.unusual",
            "unicode.mystery"
        ]
    );
    assert_eq!(names("한글 😀", "office"), ["office.rtf"]);
    assert!(names("hidden metadata", "office").is_empty());
}
#[test]
fn searches_legacy_hwp_paragraphs_tables_and_captions() {
    use std::io::Write;

    fn units(out: &mut Vec<u8>, values: &[u16]) {
        out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
    }

    fn paragraph(out: &mut Vec<u8>, shape_size: usize, chars: u16, styled: bool) {
        let mut header = [0; 12];
        header[0] = u8::from(!styled);
        header[1..3].copy_from_slice(&chars.to_le_bytes());
        header[3] = 1;
        header[5] = u8::from(styled);
        out.extend(header);
        out.resize(out.len() + shape_size, 0);
        if styled {
            out.extend([0; 187]);
        }
        out.extend([0; 14]);
        if styled {
            out.resize(out.len() + 1 + shape_size, 0);
            out.extend(std::iter::repeat_n(1, usize::from(chars) - 1));
        }
    }

    let (_temp, root, home) = fixture();
    let korean = [0xd065, 0x8b69, 32, 0x88f1, 0xac82, 13]; // 한글 검색 in HNC.
    let cell = [0xce61, 32, 0x1f02, 0x1f62, 0x4000, 13]; // 표 あア伽 in HNC.
    for (version, groups, compressed) in [("2.00", 5, false), ("2.10", 7, true), ("3.00", 7, true)]
    {
        let shape_size = 10 + 3 * groups;
        let mut body = vec![0; 2 + 40 + (groups - 1) * 2 + 2 + 20 + shape_size + 187];
        body[0] = 1;
        body[40 + groups * 2] = 1;
        paragraph(&mut body, shape_size, korean.len() as u16, true);
        units(&mut body, &korean);

        paragraph(&mut body, shape_size, 5, false);
        units(&mut body, &[10, 0, 0, 10]);
        let mut table = [0; 84 + 27];
        table[80] = 1;
        body.extend(table);
        paragraph(&mut body, shape_size, cell.len() as u16, true);
        units(&mut body, &cell);
        body.resize(body.len() + 12 + shape_size, 0);
        let caption: Vec<_> = "Table caption".encode_utf16().chain([13]).collect();
        paragraph(&mut body, shape_size, caption.len() as u16, false);
        units(&mut body, &caption);
        body.resize(body.len() + 12 + shape_size, 0);
        units(&mut body, &[13]);
        body.resize(body.len() + 12 + shape_size, 0);

        let mut file =
            format!("HWP Document File V{version} \x1a\x01\x02\x03\x04\x05").into_bytes();
        file.resize(30 + 128 + 1008 + 4, 0);
        file[30 + 124] = u8::from(compressed);
        file[30 + 126] = 4;
        if compressed {
            let mut encoder =
                flate2::write::DeflateEncoder::new(file, flate2::Compression::default());
            encoder.write_all(&body).unwrap();
            file = encoder.finish().unwrap();
            if version == "2.10" {
                let mut crc = flate2::Crc::new();
                crc.update(&body);
                file.extend(crc.sum().to_le_bytes());
                file.extend((body.len() as u32).to_le_bytes());
            }
        } else {
            file.extend(body);
            let mut protected = file.clone();
            protected[30 + 96] = 1;
            fs::write(root.join("protected.hwp"), protected).unwrap();
            let mut truncated = file.clone();
            truncated.truncate(30 + 128 + 1008 + 4 + 3);
            fs::write(root.join("truncated.hwp"), truncated).unwrap();
        }
        fs::write(root.join(format!("v{version}.HWP")), file).unwrap();
    }

    let mut modern = cfb::create(root.join("modern.hwp")).unwrap();
    let mut header = [0; 40];
    header[..17].copy_from_slice(b"HWP Document File");
    header[35] = 5;
    modern
        .create_stream("/FileHeader")
        .unwrap()
        .write_all(&header)
        .unwrap();
    modern.create_storage("/BodyText").unwrap();
    let text: Vec<_> = "한글 검색".encode_utf16().chain([13]).collect();
    let mut record = (67 | ((text.len() as u32 * 2) << 20))
        .to_le_bytes()
        .to_vec();
    units(&mut record, &text);
    modern
        .create_stream("/BodyText/Section0")
        .unwrap()
        .write_all(&record)
        .unwrap();
    modern.flush().unwrap();
    drop(modern);

    ok(&home, &["--reindex"]);
    let legacy = ["v2.00.HWP", "v2.10.HWP", "v3.00.HWP"];
    // The isolated parser rejects the protected and truncated fixtures.
    // Neither rejection should turn a successful search into an I/O error.
    for (term, code) in [("Table caption", 0), ("absent", 1)] {
        let result = cli(&home, &[term, "--ext", "hwp", "--diagnostics"]);
        assert_eq!(result.status.code(), Some(code), "{result:?}");
        let stats: serde_json::Value = serde_json::from_slice(&result.stderr).unwrap();
        assert_eq!(stats["skipped_files"], 2);
    }
    for (term, filter, value, expected) in [
        (
            "한글 검색",
            "--types",
            "office",
            ["modern.hwp", legacy[0], legacy[1], legacy[2]].as_slice(),
        ),
        ("표 あア伽", "--ext", "hwp", legacy.as_slice()),
        ("Table caption", "--types", "all", legacy.as_slice()),
        ("검색표", "--types", "office", &[]),
    ] {
        let hits = ok(&home, &["--content", term, filter, value, "--json"]);
        let mut names: Vec<_> = hits
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(names, expected, "{term}");
    }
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
            let names = result.as_array().unwrap().iter()
                .map(|hit| hit["name"].as_str().unwrap()).collect::<Vec<_>>();
            assert_eq!(names, ["BD12.TXT", "prefixbd007.txt"]);
        }
        let untouched = ok(&home, &["--search", r"(?i).\*bd[0-9]+\\.txt$", "--regex", "--path", "--json"]);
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

fn text_pdf() -> lopdf::Document {
    use lopdf::{Dictionary, Document, Object, Stream, dictionary};

    let mut pdf = Document::with_version("1.5");
    let pages = pdf.new_object_id();
    let latin = pdf.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding"
    });
    let cmap = pdf.add_object(Stream::new(
        Dictionary::new(),
        br#"
/CIDInit /ProcSet findresource begin 12 dict begin begincmap
/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def
/CMapName /Test def /CMapType 2 def
1 begincodespacerange <0000> <FFFF> endcodespacerange
2 beginbfchar <0001> <D55C> <0002> <AE00> endbfchar
endcmap CMapName currentdict /CMap defineresource pop end end
"#
        .to_vec(),
    ));
    let hangul = pdf.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "Hangul", "Encoding" => "Identity-H", "ToUnicode" => cmap
    });
    let resources = dictionary! { "Font" => dictionary! { "L" => latin, "K" => hangul } };
    let content = pdf.add_object(Stream::new(
        Dictionary::new(),
        b"BT /L 12 Tf [(Quarterly) -220 (revenue)] TJ /K 12 Tf 0 -15 Td <0001> Tj <0002> Tj ET"
            .to_vec(),
    ));
    let page =
        pdf.add_object(dictionary! { "Type" => "Page", "Parent" => pages, "Contents" => content });
    pdf.objects.insert(
        pages,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![Object::Reference(page)], "Count" => 1,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()], "Resources" => resources
        }),
    );
    let catalog = pdf.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    pdf.trailer.set("Root", catalog);
    pdf.compress();
    pdf
}

#[test]
fn searches_pdf_text_by_type_and_custom_extension() {
    use lopdf::{Stream, dictionary};

    let (_temp, root, home) = fixture();
    let mut pdf = text_pdf();
    pdf.save(root.join("document.PDF")).unwrap();
    ok(&home, &["--reindex"]);

    for (term, filter, value) in [
        ("quarterly revenue", "--types", "pdf"),
        ("한글", "--ext", "PDF;txt"),
    ] {
        let hits = ok(&home, &["--content", term, filter, value, "--json"]);
        assert_eq!(hits.as_array().unwrap().len(), 1, "{term}");
        assert_eq!(hits[0]["name"], "document.PDF");
    }
    let all = ok(&home, &["--content", "한글", "--types", "all", "--json"]);
    assert_eq!(all[0]["name"], "document.PDF");
    assert_eq!(ok(&home, &["--content", "한글", "--json"]), all);
    assert_eq!(
        ok(
            &home,
            &["--search", "ext:pdf", "--content", "한글", "--json"],
        ),
        all,
    );
    assert_eq!(
        ok(&home, &["--content", "한글", "--ext", "txt", "--json"]),
        serde_json::json!([]),
    );
    let cache = rusqlite::Connection::open(home.join("document-text-v1.db")).unwrap();
    assert_eq!(
        cache
            .query_row("SELECT count(*) FROM documents", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1,
    );
    let rg = &["--content", "^한글$", "--types", "pdf", "--rg", "--json"];
    for _ in 0..2 {
        let hits = ok(&home, rg);
        assert_eq!(
            hits[0]["matches"][0],
            serde_json::json!({"line_number":2,"page":1,"text":"한글","match_start":0,"match_end":6,"byte_offset":18})
        );
    }
    // The large-PDF worker uses the same line boundaries as the in-process parser.
    pdf.add_object(Stream::new(
        dictionary! { "Subtype" => "Image" },
        vec![0; 32 << 20],
    ));
    pdf.save(root.join("large.PDF")).unwrap();
    ok(&home, &["--reindex"]);
    let hits = ok(&home, rg);
    assert_eq!(hits.as_array().unwrap().len(), 2);
    assert_eq!(hits[1]["name"], "large.PDF");
    assert_eq!(hits[1]["matches"], hits[0]["matches"]);
    assert_eq!(
        ok(
            &home,
            &[
                "--content",
                "quarterly revenue",
                "--types",
                "text",
                "--json"
            ]
        ),
        serde_json::json!([])
    );
}

#[test]
fn rg_reports_pdf_page_numbers() {
    let (_temp, root, home) = fixture();
    let mut pdf = text_pdf();
    let first = *pdf.get_pages().values().next().unwrap();
    let (pages_id, contents) = {
        let page = pdf.get_object(first).unwrap().as_dict().unwrap();
        (
            page.get(b"Parent").unwrap().as_reference().unwrap(),
            page.get(b"Contents").unwrap().clone(),
        )
    };
    let second = pdf.add_object(lopdf::dictionary! {
        "Type" => "Page", "Parent" => pages_id, "Contents" => contents
    });
    let pages = pdf.get_object_mut(pages_id).unwrap().as_dict_mut().unwrap();
    let mut kids = pages.get(b"Kids").unwrap().as_array().unwrap().clone();
    kids.push(second.into());
    pages.set("Kids", kids);
    pages.set("Count", 2i64);
    pdf.save(root.join("pages.PDF")).unwrap();
    ok(&home, &["--reindex"]);
    let hits = ok(
        &home,
        &["--content", "^한글$", "--types", "pdf", "--rg", "--json"],
    );
    let matches = hits[0]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["page"], 1);
    assert_eq!(matches[1]["page"], 2);
    let plain = cli(&home, &["--content", "^한글$", "--types", "pdf", "--rg"]);
    assert!(plain.status.success());
    assert_eq!(
        String::from_utf8(plain.stdout).unwrap(),
        format!(
            "{}\npage 1:한글\npage 2:한글\n",
            root.join("pages.PDF").display()
        )
    );
}

fn write_docx(path: &Path, term: &str) {
    use std::io::Write;

    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    zip.start_file(
        "word/document.xml",
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
    )
    .unwrap();
    write!(
        zip,
        "<document><p><t>{term}</t></p><p><t>Later paragraph</t></p></document>"
    )
    .unwrap();
    zip.finish().unwrap();
}

#[test]
fn content_search_reuses_document_cache_and_preserves_order() {
    let (_temp, root, home) = fixture();
    let doc = root.join("000.docx");
    write_docx(&doc, "Shared term");
    for i in 1..=20 {
        fs::write(root.join(format!("{i:03}.txt")), "Shared term").unwrap();
    }
    ok(&home, &["--reindex"]);
    let search = |term| ok(&home, &["--content", term, "--json"]);
    let hits = search("Shared term");
    assert_eq!(hits.as_array().unwrap().len(), 21);
    assert_eq!(hits[0]["name"], "000.docx");
    assert_eq!(hits[20]["name"], "020.txt");
    assert_eq!(
        ok(
            &home,
            &[
                "--content",
                "Shared term",
                "--types",
                "all",
                "--desc",
                "--limit",
                "2",
                "--json"
            ]
        ),
        serde_json::json!([hits[20], hits[19]]),
    );

    let cache = rusqlite::Connection::open(home.join("document-text-v1.db")).unwrap();
    let version = || {
        cache
            .pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let cached = version();
    assert_eq!(search("Later paragraph")[0]["name"], "000.docx");
    assert_eq!(search("termLater"), serde_json::json!([]));
    assert_eq!(version(), cached);

    let before = fs::metadata(&doc).unwrap();
    write_docx(&doc, "Edited term");
    let file = fs::File::options().write(true).open(&doc).unwrap();
    assert_eq!(file.metadata().unwrap().len(), before.len());
    file.set_modified(before.modified().unwrap()).unwrap();
    drop(file);
    assert_eq!(search("Edited term")[0]["name"], "000.docx");
    assert_eq!(search("Shared term").as_array().unwrap().len(), 20);
    assert_ne!(version(), cached);

    let settings = home.join("settings.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    config["document_cache_mib"] = 0.into();
    fs::write(settings, serde_json::to_vec(&config).unwrap()).unwrap();
    write_docx(&doc, "Uncached term");
    let before = version();
    assert_eq!(search("Uncached term")[0]["name"], "000.docx");
    assert_eq!(version(), before);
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
