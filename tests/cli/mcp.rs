use super::support::{CLI_EXE, MCP_INITIALIZE, cli, fixture, ok, text_pdf, write_docx};
use std::{fs, os::windows::process::CommandExt, path::Path, process::Command};

fn payload(response: &serde_json::Value) -> serde_json::Value {
    serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap()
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
        assert_eq!(data["results"], json!([expected[offset]]));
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
        payload(&call(
            "search_files",
            json!({"query":"dupe:stem inside.txt"})
        ))["results"],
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
