use crate::{config::Config, content::Request, index, search};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

const SEARCH_INSTRUCTIONS: &str = concat!(
    "Always use an absolute Windows path in a path: filter. ",
    "For a workspace or folder search, include its path: filter in the query argument ",
    "of every search_files and search_content call.\n",
    "Use one backslash per separator in the decoded query. ",
    r#"For example, path:"D:\Projects\My Workspace\*" includes files in that folder and its subfolders."#,
    "\nFor structured arguments, pass the decoded query string and let the client serialize it. ",
    "When writing raw JSON, escape each backslash and each quote in the query once. ",
    r#"For example, pass {"query":"path:\"D:\\Projects\\My Workspace\\*\""}."#,
    "\nBoth search tools accept the same filters in query. ",
    "For search_content, put the literal text to find inside files in text.\n",
    "dc: filters by creation date and dm: filters by last modification date. ",
    "Use a local calendar date in YYYY-MM-DD format, today, or yesterday. ",
    "Prefix the date with =, >, >=, <, or <=. A bare date or = matches the entire day. ",
    "Use >= and <= to include the specified day. ",
    "For example, dc:today matches entries created today, and dm:>=2026-01-01 dm:<2026-02-01 matches entries modified in January 2026.\n",
    "Use file: or folder: for entry type, ext:pdf;docx for a list of file extensions, ",
    "drive:D for a drive, size:>=10MB to compare sizes, and hidden:no or system:yes for Windows attributes. ",
    "Size comparisons support =, >, >=, <, and <=. Units are bytes by default, and KB, MB, GB, and TB use powers of 1024.\n",
    "Plain terms match filenames. Double quotes keep spaces together, and * and ? are wildcards. ",
    "Spaces or AND require all terms, OR or | matches either group, and ! or NOT excludes a term. ",
    "For a folder-scoped OR query, repeat the path: filter in every group."
);

pub fn client_config(executable: &Path, data_dir: Option<&Path>) -> Result<String> {
    let command = executable
        .to_str()
        .context("MCP requires a Unicode executable path")?;
    let mut args = vec!["--mcp"];
    if let Some(path) = data_dir {
        args.extend([
            "--data-dir",
            path.to_str()
                .context("MCP requires a Unicode data directory")?,
        ]);
    }
    Ok(serde_json::to_string_pretty(&json!({
        "mcpServers": { "rseeklite": { "command": command, "args": args } }
    }))?)
}

#[cfg(test)]
#[test]
fn client_config_preserves_windows_paths() {
    let command = r"C:\검색 도구\RSeekLite.exe";
    let data_dir = r"D:\휴대용 데이터\RSeekLite";
    for (profile, args) in [
        (None, json!(["--mcp"])),
        (
            Some(Path::new(data_dir)),
            json!(["--mcp", "--data-dir", data_dir]),
        ),
    ] {
        let config = client_config(Path::new(command), profile).unwrap();
        let config: Value = serde_json::from_str(&config).unwrap();
        assert_eq!(
            config,
            json!({
                "mcpServers": { "rseeklite": { "command": command, "args": args } }
            })
        );
    }
}

fn definitions() -> Value {
    let mut props = json!({
        "query": {
            "type": "string",
            "description": format!("Filter candidate files by name, extension, path, or other metadata. {SEARCH_INSTRUCTIONS}")
        },
        "limit": {"type": "integer", "minimum": 1, "maximum": 200},
        "offset": {"type": "integer", "minimum": 0},
        "sort": {"enum": ["name", "path", "size", "date"]},
        "descending": {"type": "boolean"},
        "case_sensitive": {"type": "boolean"},
        "whole_word": {"type": "boolean"}
    });
    let tool = |name: &str, description: &str, properties: Value, required: Value| json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},"annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}});
    let names = tool(
        "search_files",
        "Search the local RSeekLite filename index.",
        props.clone(),
        json!(["query"]),
    );
    props["text"] =
        json!({"type":"string","description":"Literal text to find inside candidate files"});
    props["types"] = json!({"enum":["text","office","pdf","all","custom"]});
    props["extensions"] =
        json!({"type":"string","description":"Semicolon-separated list for the custom preset"});
    json!({"tools":[names,tool("search_content","Read matching text, Office, or PDF files locally, using the current user's permissions.",props,json!(["text"])),tool("index_status","Inspect configured roots, index availability, and engine state.",json!({}),json!([]))]})
}
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Args {
    query: String,
    text: String,
    types: String,
    extensions: String,
    limit: Option<u64>,
    offset: u64,
    sort: String,
    descending: bool,
    case_sensitive: bool,
    whole_word: bool,
}
fn call(params: &Value, cancel: Arc<AtomicBool>) -> Result<Value> {
    let name = params["name"].as_str().context("Expected tool name")?;
    let value = params.get("arguments").cloned().unwrap_or(json!({}));
    let c = Config::load()?;
    if name == "index_status" {
        ensure!(value == json!({}), "index_status takes no arguments");
        let state =
            std::fs::read_to_string(crate::config::home()?.join("engine.txt")).unwrap_or_default();
        return match index::reader(&c) {
            Ok(db) => Ok(
                json!({"ready":true,"records":db.query_row("SELECT count(*) FROM files",[],|r|r.get::<_,i64>(0))?,"roots":c.targets,"engine":state,"version":index::VERSION}),
            ),
            Err(e) => {
                Ok(json!({"ready":false,"roots":c.targets,"engine":state,"detail":e.to_string()}))
            }
        };
    }
    let a: Args = serde_json::from_value(value)?;
    let limit = a.limit.unwrap_or(50);
    ensure!((1..=200).contains(&limit), "limit must be 1–200");
    let end = a.offset.checked_add(limit + 1).context("Offset overflow")?;
    let content = match name {
        "search_files" => {
            ensure!(!a.query.trim().is_empty(), "Enter a filename query");
            None
        }
        "search_content" => Some(search::ContentSearch::Preset(Request {
            text: a.text,
            types: a.types,
            extensions: a.extensions,
        })),
        _ => anyhow::bail!("Unknown tool"),
    };
    let opts = search::Options {
        case: a.case_sensitive,
        word: a.whole_word,
        sort: a.sort,
        desc: a.descending,
        content,
        ..Default::default()
    };
    let start = Instant::now();
    let db = index::reader(&c)?;
    db.execute_batch("BEGIN")?;
    let plan = search::plan(&db, &a.query, &opts, Some(end))?;
    let mut results = Vec::new();
    let mut n = 0;
    let mut bytes = 0;
    let (_, _, _, skipped) = search::stream(&db, &plan, cancel, |id| {
        if n >= a.offset && results.len() < limit as usize && bytes < 512 * 1024 {
            let h = search::hit(&db, id)?;
            let item = h.json();
            bytes += serde_json::to_vec(&item)?.len();
            results.push(item);
        }
        n += 1;
        Ok(())
    })?;
    let next = a.offset + results.len() as u64;
    Ok(
        json!({"results":results,"next_offset":if n>next{Some(next)}else{None},"skipped_files":skipped,"elapsed_ms":start.elapsed().as_secs_f64()*1000.}),
    )
}
fn send(v: Value) -> Result<()> {
    let mut w = io::stdout().lock();
    serde_json::to_writer(&mut w, &v)?;
    w.write_all(b"\n")?;
    w.flush()?;
    Ok(())
}
fn error(id: &Value, code: i32, msg: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":msg}})
}
pub fn run() -> Result<()> {
    let mut input = io::stdin().lock();
    let mut frame = Vec::new();
    let mut initialized = false;
    let active = Arc::new(Mutex::new(HashMap::<String, Arc<AtomicBool>>::new()));
    let mut jobs = Vec::<std::thread::JoinHandle<()>>::new();
    loop {
        frame.clear();
        if (&mut input).take(1_048_577).read_until(b'\n', &mut frame)? == 0 {
            break;
        }
        if frame.len() > 1_048_576 {
            if frame.last() != Some(&b'\n') {
                input.skip_until(b'\n')?;
            }
            send(error(&Value::Null, -32700, "Frame too large"))?;
            continue;
        }
        let req: Value = match serde_json::from_slice(&frame) {
            Ok(v) => v,
            Err(_) => {
                send(error(&Value::Null, -32700, "Invalid JSON"))?;
                continue;
            }
        };
        let method = req["method"].as_str().unwrap_or("");
        let id = &req["id"];
        let p = &req["params"];
        if req["jsonrpc"] != "2.0" || method.is_empty() {
            send(error(&Value::Null, -32600, "Invalid request"))?;
            continue;
        }
        if id.is_null() {
            if method == "notifications/cancelled"
                && let Some(f) = active.lock().unwrap().get(&p["requestId"].to_string())
            {
                f.store(true, Ordering::Relaxed);
            }
            continue;
        }
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            send(error(&Value::Null, -32600, "Invalid request id"))?;
            continue;
        }
        let result = match method {
            "initialize" => {
                initialized = true;
                let requested = p["protocolVersion"].as_str().unwrap_or("");
                let version = match requested {
                    "2025-06-18" | "2025-03-26" | "2024-11-05" => requested,
                    _ => "2025-11-25",
                };
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "rseeklite", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": SEARCH_INSTRUCTIONS
                })
            }
            "ping" => json!({}),
            "server/discover" => {
                send(error(id, -32601, "Use the initialize handshake"))?;
                continue;
            }
            _ if !initialized => {
                send(error(id, -32002, "Initialize the session first"))?;
                continue;
            }
            "tools/list" => definitions(),
            "tools/call" => {
                jobs.retain(|h| !h.is_finished());
                let key = id.to_string();
                let flag = Arc::new(AtomicBool::new(false));
                {
                    let mut a = active.lock().unwrap();
                    if a.len() >= 4 || a.contains_key(&key) {
                        send(error(id, -32000, "Server busy or duplicate id"))?;
                        continue;
                    }
                    a.insert(key.clone(), flag.clone());
                }
                let jobs_map = active.clone();
                let id = id.clone();
                let p = p.clone();
                jobs.push(std::thread::spawn(move||{let result=match call(&p,flag){Ok(v)=>json!({"content":[{"type":"text","text":v.to_string()}],"structuredContent":v,"isError":false}),Err(e)=>json!({"content":[{"type":"text","text":format!("{e:#}")}],"isError":true})};let _=send(json!({"jsonrpc":"2.0","id":id,"result":result}));jobs_map.lock().unwrap().remove(&key);}));
                continue;
            }
            _ => {
                send(error(id, -32601, "Method not found"))?;
                continue;
            }
        };
        send(json!({"jsonrpc":"2.0","id":id,"result":result}))?;
    }
    for h in jobs {
        let _ = h.join();
    }
    Ok(())
}
