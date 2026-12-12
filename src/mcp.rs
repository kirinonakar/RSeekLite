mod pages;

use crate::{
    config::{Config, TRAY_RELEASE_SECONDS},
    content::{DEFAULT_PRESET, LineLimits, LineMatches, Request, SearchRoot, absolute_path},
    index, search, search_cache, tray, watcher,
};
use anyhow::{Context, Result, ensure};
use pages::{PAGE_BYTES, Revision, Sessions};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const SEARCH_INSTRUCTIONS: &str = concat!(
    "For a workspace or folder search, pass its absolute Windows path in folder. ",
    "The scope includes descendants and applies to every branch of the query. ",
    r#"For example, pass {"folder":"D:\\Projects\\My Workspace","query":"ext:pdf"} in raw JSON."#,
    "\nBoth search tools accept the same filters in query. ",
    "For search_content, use text for a literal search, or set rg to true to search each line with a regular expression and include matching lines. Set fixed to true with rg to match the text as a literal string.\n",
    "Omit types to search all supported file formats, including plain text, Office documents, and PDF text layers.\n",
    "Use dm: or date-modified: for modification dates, dc: or date-created: for creation dates, and da: for access dates. ",
    "For example, tip.txt dm:2026-01-01..2026-10-12 includes both local calendar dates. ",
    "Use YYYY-MM-DD, YYYY-MM, YYYY, today, yesterday, thismonth, thisyear, or a rolling interval like 7days. ",
    "Compare with =, !=, <, <=, >=, or >. An inclusive date comparison includes the entire day.\n",
    "Use file: or folder: for entry type, ext:pdf;docx for a list of extensions, size:1MB..10MB for a size range, ",
    "and attr:hs to require both Hidden and System. Use parent: for direct children and ancestor: for all descendants of an absolute path.\n",
    "Plain terms match filenames. Double quotes keep spaces together, and * and ? are wildcards. ",
    "Spaces or AND require both terms. | matches either term and binds before spaces. ! or NOT excludes a term. ",
    "Group with < >, as in <report draft>|receipt. Use path: for full paths, whole: for an exact filename, ",
    "case: for case sensitivity, regex: for an inline regular expression, and content:\"release notes\" for a document text filter. ",
    "Windows file properties such as width:, title:, and artist: depend on the available metadata. ",
    "Use ㅎㄱ or initial:ㅎㄱ to match consecutive Hangul initials, such as 한글. ",
    "For long searches, start with paginate:true. A page may be partial or empty after about two seconds. ",
    "Keep passing next_cursor as cursor to the same tool until it is null, even if the cursor repeats. ",
    "If you stop early, call close_search with the latest cursor to cancel the remaining work. ",
    "For early text matches use search_content with paginate:true and as_completed:true, without sort."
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

fn definitions(structured: bool) -> Value {
    let mut props = json!({
        "query": {
            "type": "string",
            "description": format!("Filter candidate files by name, extension, path, or other metadata. {SEARCH_INSTRUCTIONS}")
        },
        "folder": {
            "type": "string",
            "description": "Absolute Windows directory. Searches its descendants, across all query branches."
        },
        "limit": {"type": "integer", "minimum": 1, "maximum": 200},
        "offset": {"type": "integer", "minimum": 0},
        "paginate": {"type": "boolean", "description": "Start a snapshot. Each page waits up to about two seconds for results and can return an empty page with a continuation cursor."},
        "cursor": {"type": "string", "description": "The previous page's next_cursor. Pass only cursor and an optional limit."},
        "sort": {"enum": ["name", "path", "size", "date", "relevance"]},
        "descending": {"type": "boolean"},
        "case_sensitive": {"type": "boolean", "description": "Use case-sensitive matching. Defaults to false."},
        "whole_word": {"type": "boolean"}
    });
    let tool = |name: &str, description: &str, properties: Value, required: Value| json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},"annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}});
    let names = tool(
        "search_files",
        "Search the local RSeekLite filename index. Supply a query, a folder, or both.",
        props.clone(),
        json!([]),
    );
    props["text"] = json!({"type":"string","description":"Literal text to find, or a regular expression with rg enabled"});
    props["rg"] = json!({"type":"boolean","description":"Return matching lines with 1-based line numbers. Treat text as a case-insensitive regular expression unless case_sensitive is true."});
    props["fixed"] = json!({"type":"boolean","description":"With rg, match text as a literal string instead of a regular expression (the -F option)."});
    props["types"] = json!({
        "enum": ["text", "office", "pdf", "all", "custom"],
        "default": default_content_types(),
        "description": "File type preset. Defaults to all supported file formats."
    });
    props["extensions"] =
        json!({"type":"string","description":"Semicolon-separated list for the custom preset"});
    props["as_completed"] = json!({"type":"boolean","description":"With paginate:true, return files in completion order. Omit sort and descending. Published cursor positions stay fixed."});
    let mut content = tool(
        "search_content",
        "Read matching text, Office, or PDF files locally, using the current user's permissions.",
        props,
        json!([]),
    );
    content["inputSchema"]["anyOf"] = json!([{"required":["text"]},{"required":["cursor"]}]);
    let status = tool(
        "index_status",
        "Inspect indexed roots, index availability, tray host state, and last index update.",
        json!({}),
        json!([]),
    );
    let mut close = tool(
        "close_search",
        "Cancel a cursor search and release its snapshot. Pass a next_cursor from either search tool.",
        json!({"cursor":{"type":"string","maxLength":80}}),
        json!(["cursor"]),
    );
    close["annotations"]["readOnlyHint"] = json!(false);
    close["annotations"]["idempotentHint"] = json!(true);
    let mut tools = [names, content, status, close];
    if structured {
        let search_schema = json!({
            "type":"object",
            "required":["results","next_offset","index_generation","index_revision","skipped_files","timed_out_files","search_engine","elapsed_ms"],
            "properties":{
                "results":{"type":"array","items":{
                    "type":"object","required":["id","name","path","directory","size","modified"],
                    "properties":{
                        "id":{"type":"integer"},"name":{"type":"string"},"path":{"type":"string"},
                        "directory":{"type":"boolean"},"size":{"type":["integer","null"]},
                        "modified":{"type":["integer","null"]},"path_utf16":{"type":"array","items":{"type":"integer"}},
                        "matches":{"type":"array","items":{"type":"object","required":["line_number","text"],
                            "properties":{"line_number":{"type":"integer"},"text":{"type":"string"},"page":{"type":"integer"},"truncated":{"type":"boolean"},
                                "match_start":{"type":"integer","description":"First matching byte in the decoded UTF-8 line, zero-based."},
                                "match_end":{"type":"integer","description":"Exclusive end byte in the same line."},
                                "byte_offset":{"type":"integer","description":"Zero-based match offset in the decoded or extracted UTF-8 text."},
                                "preview_start":{"type":"integer","description":"Byte offset of text in the line, omitted when zero."}}}},
                        "matches_truncated":{"type":"boolean"}
                    }
                }},
                "next_cursor":{"type":["string","null"]},"next_offset":{"type":["integer","null"]},
                "index_generation":{"type":["string","null"]},"index_revision":{"type":["integer","null"]},
                "skipped_files":{"type":["integer","null"]},"timed_out_files":{"type":["integer","null"]},
                "search_engine":{"enum":["mmap","sqlite",null]},"elapsed_ms":{"type":"number"},
                "truncated":{"type":"boolean"},"search_in_progress":{"type":"boolean"}
            }
        });
        tools[0]["outputSchema"] = search_schema.clone();
        tools[1]["outputSchema"] = search_schema;
        tools[2]["outputSchema"] = json!({
            "type":"object","required":["ready","index_available","roots","engine","host_running","last_updated"],
            "properties":{"ready":{"type":"boolean"},"index_available":{"type":"boolean"},
                "roots":{"type":"array","items":{"type":"string"}},"engine":{"type":"string"},
                "host_running":{"type":"boolean"},"last_updated":{"type":["string","null"]},
                "records":{"type":"integer"},"version":{"type":"integer"},"detail":{"type":"string"}}
        });
        tools[3]["outputSchema"] = json!({"type":"object","required":["closed"],"properties":{"closed":{"type":"boolean"}}});
    }
    json!({"tools":tools})
}
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Args {
    query: String,
    folder: Option<PathBuf>,
    text: Option<String>,
    rg: bool,
    fixed: bool,
    #[serde(default = "default_content_types")]
    types: String,
    extensions: String,
    limit: Option<u64>,
    offset: u64,
    paginate: bool,
    as_completed: bool,
    cursor: Option<String>,
    sort: String,
    descending: bool,
    case_sensitive: Option<bool>,
    whole_word: bool,
}

fn default_content_types() -> String {
    DEFAULT_PRESET.into()
}

const CACHE_IDLE: Duration = Duration::from_secs(TRAY_RELEASE_SECONDS as u64);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

struct CachedIndex {
    cache: Arc<search_cache::Cache>,
    last_used: Instant,
}

struct SearchCache {
    index: Arc<Mutex<Option<CachedIndex>>>,
    pages: Arc<Sessions>,
    wake: mpsc::SyncSender<()>,
    allow_root: Option<Arc<SearchRoot>>,
}

impl SearchCache {
    fn new(allow_root: Option<SearchRoot>) -> Result<Self> {
        let index = Arc::new(Mutex::new(None::<CachedIndex>));
        let (wake, events) = mpsc::sync_channel(1);
        let idle_index = index.clone();
        let pages = Arc::new(Sessions::default());
        let idle_pages = pages.clone();
        std::thread::Builder::new().spawn(move || {
            loop {
                let wait = {
                    let mut entry = idle_index.lock().unwrap_or_else(|err| err.into_inner());
                    if entry
                        .as_ref()
                        .is_some_and(|entry| entry.last_used.elapsed() >= CACHE_IDLE)
                    {
                        *entry = None;
                    }
                    entry
                        .as_ref()
                        .map(|entry| CACHE_IDLE.saturating_sub(entry.last_used.elapsed()))
                };
                if let Some(wait) = [wait, idle_pages.reap()].into_iter().flatten().min() {
                    if events.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Disconnected) {
                        break;
                    }
                } else if events.recv().is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            index,
            pages,
            wake,
            allow_root: allow_root.map(Arc::new),
        })
    }

    fn view(
        &self,
        db: &rusqlite::Connection,
        path: PathBuf,
        c: &Config,
    ) -> Option<search_cache::View> {
        let mut entry = self.index.lock().unwrap_or_else(|err| err.into_inner());
        if entry.as_ref().is_some_and(|entry| entry.cache.path != path) {
            *entry = None;
        }
        let entry = entry.get_or_insert_with(|| CachedIndex {
            cache: search_cache::Cache::new(path),
            last_used: Instant::now(),
        });
        // Validate one mapping per request burst. Each view still reflects its
        // own pinned database revision, and the idle cache holds no connection.
        let view = entry.cache.saved_view(db, c);
        entry.last_used = Instant::now();
        let _ = self.wake.try_send(());
        view
    }
}

struct Query {
    db: rusqlite::Connection,
    path: PathBuf,
    text: String,
    options: search::Options,
    lines: bool,
}

impl Query {
    fn open(
        c: &Config,
        text: String,
        options: search::Options,
        lines: bool,
    ) -> Result<(Self, Revision)> {
        if let (Some(root), Some(folder)) = (&options.allow_root, &options.folder) {
            root.resolve(folder)?;
        }
        let (path, db) = index::active_reader(c)?;
        db.execute_batch("BEGIN")?;
        let revision = Revision {
            generation: path
                .file_name()
                .context("Invalid generation")?
                .to_string_lossy()
                .into_owned(),
            revision: index::search_revision(&db)?,
        };
        Ok((
            Self {
                db,
                path,
                text,
                options,
                lines,
            },
            revision,
        ))
    }

    fn stream(
        &self,
        c: &Config,
        cache: &SearchCache,
        cancel: Arc<AtomicBool>,
        end: Option<u64>,
        as_completed: bool,
        mut emit: impl FnMut(i64, Option<LineMatches>) -> Result<()>,
    ) -> Result<search::SearchStats> {
        if let Some(query) = search_cache::Names::query(&self.text, &self.options)
            && let Some(view) = cache.view(&self.db, self.path.clone(), c)
            && view.stream(&self.db, &query, &self.options, &cancel, 48, end, |id| {
                emit(id, None)
            })?
        {
            return Ok(search::SearchStats {
                mapped: true,
                ..Default::default()
            });
        }
        let plan = search::plan_cancellable(&self.db, &self.text, &self.options, end, &cancel)?;
        let limits = self.lines.then_some(LineLimits {
            count: 100,
            line_bytes: 4096,
            total_bytes: 48 << 10,
            ..LineLimits::UNLIMITED
        });
        let order = if as_completed {
            search::BodyOrder::Completion
        } else {
            search::BodyOrder::Sorted
        };
        Ok(
            search::stream_results(&self.db, &plan, cancel, None, order, limits, |id, lines| {
                if let Some(id) = id {
                    emit(id, self.lines.then_some(lines))?;
                }
                Ok(())
            })?
            .3,
        )
    }
}

fn index_status(c: &Config, root: Option<&SearchRoot>) -> Result<Value> {
    let host = tray::host_running(&c.app_home)?;
    let state = if host {
        std::fs::read_to_string(c.app_home.join("engine.txt")).unwrap_or_default()
    } else {
        "Stopped".to_owned()
    };
    let engine = if root.is_some() && state.starts_with("Error:") {
        "Error"
    } else {
        &state
    };
    let mut status = json!({
        "ready": false,
        "index_available": false,
        "roots": root.map_or_else(|| c.targets.clone(), |root| vec![root.path.clone()]),
        "engine": engine,
        "host_running": host,
        "last_updated": null
    });
    match index::active_reader(c) {
        Ok((path, db)) => {
            db.execute_batch("BEGIN")?;
            let mut records = 0i64;
            if let Some(root) = root {
                if index::scope_roots(&db, &root.path)?.is_empty() {
                    status["detail"] = json!("No index coverage for --allow-root");
                    return Ok(status);
                }
                search::folder_candidates(&db, &root.path, false, |_| {
                    records += 1;
                    Ok(())
                })?;
            } else {
                records = db.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
            }
            status["ready"] = json!(host && engine == "Ready");
            status["index_available"] = json!(true);
            status["records"] = json!(records);
            status["version"] = json!(index::VERSION);
            status["last_updated"] = json!(
                watcher::last_updated(&c.app_home, &path)
                    .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
            );
        }
        Err(error) => {
            status["detail"] = if root.is_some() {
                json!("Index unavailable")
            } else {
                json!(error.to_string())
            };
        }
    }
    Ok(status)
}

fn call(params: &Value, cancel: Arc<AtomicBool>, cache: &Arc<SearchCache>) -> Result<Value> {
    ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
    let name = params["name"].as_str().context("Expected tool name")?;
    let value = params.get("arguments").cloned().unwrap_or(json!({}));
    if name == "close_search" {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Close {
            cursor: String,
        }
        let args: Close = serde_json::from_value(value)?;
        return Ok(json!({"closed":cache.pages.close(&args.cursor)?}));
    }
    if name == "index_status" {
        let c = Config::load()?;
        ensure!(value == json!({}), "index_status takes no arguments");
        return index_status(&c, cache.allow_root.as_deref());
    }
    let name = match name {
        "search_files" => "search_files",
        "search_content" => "search_content",
        _ => anyhow::bail!("Unknown tool"),
    };
    let a: Args = serde_json::from_value(value.clone())?;
    let limit = a.limit.unwrap_or(50);
    ensure!((1..=200).contains(&limit), "limit must be 1–200");
    if let Some(cursor) = a.cursor {
        ensure!(
            value.as_object().is_some_and(|args| args
                .keys()
                .all(|key| matches!(key.as_str(), "cursor" | "limit"))),
            "Pass only cursor and an optional limit for the next page"
        );
        return cache.pages.page(name, &cursor, limit as usize, &cancel);
    }
    ensure!(
        !a.paginate || a.offset == 0,
        "Start a cursor search at offset zero"
    );
    ensure!(
        !a.as_completed
            || (name == "search_content" && a.paginate && a.sort.is_empty() && !a.descending),
        "as_completed requires search_content with paginate:true and no sort or descending order"
    );
    let end = a.offset.checked_add(limit + 1).context("Offset overflow")?;
    let c = Config::load()?;
    let folder = a
        .folder
        .as_deref()
        .map(absolute_path)
        .transpose()
        .context("folder must be an absolute Windows path")?;
    let case = a.case_sensitive.unwrap_or(false);
    let content = if name == "search_content" {
        Some(search::ContentSearch::Preset(Request {
            text: a.text.context("Enter content search text")?,
            types: a.types,
            extensions: a.extensions,
            rg_case: (a.rg && !a.fixed).then_some(case),
        }))
    } else {
        ensure!(!a.rg, "rg is available with search_content");
        ensure!(
            folder.is_some() || cache.allow_root.is_some() || !a.query.trim().is_empty(),
            "Enter a filename query or folder"
        );
        None
    };
    let opts = search::Options {
        case,
        word: a.whole_word,
        sort: a.sort,
        desc: a.descending,
        content,
        document_cache_mib: Some(c.document_cache_mib()),
        document_timeout_seconds: Some(c.document_timeout_seconds),
        allow_root: cache.allow_root.clone(),
        folder,
        ..Default::default()
    };
    let start = Instant::now();
    if a.paginate {
        let snapshot = cache.pages.start(name, a.as_completed)?;
        let writer = snapshot.clone();
        let writer_cache = cache.clone();
        let _ = cache.wake.try_send(());
        let job = std::thread::Builder::new().spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                let (query, revision) = Query::open(&c, a.query, opts, a.rg)?;
                writer.set_revision(revision);
                let mut parents = HashMap::new();
                query.stream(
                    &c,
                    &writer_cache,
                    writer.cancel.clone(),
                    None,
                    a.as_completed,
                    |id, lines| {
                        if parents.len() >= 1024 {
                            parents.clear();
                        }
                        writer.push(
                            &search::page_hit(&query.db, id, &mut parents)?
                                .json_with_matches(lines),
                        )
                    },
                )
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Search request failed unexpectedly")));
            writer.finish(result);
        });
        let page = job
            .map_err(anyhow::Error::from)
            .and_then(|_| snapshot.page(0, limit as usize, &cancel, start));
        if page.is_err() {
            cache.pages.remove(&snapshot);
        }
        return page;
    }
    let (query, revision) = Query::open(&c, a.query, opts, a.rg)?;
    let mut results = Vec::new();
    let mut n = 0;
    let mut bytes = 0;
    let mut parents = HashMap::new();
    let emit = |id, lines| {
        if n >= a.offset && results.len() < limit as usize && bytes < PAGE_BYTES {
            let h = search::page_hit(&query.db, id, &mut parents)?;
            let item = h.json_with_matches(lines);
            let size = serde_json::to_vec(&item)?.len();
            if bytes + size <= PAGE_BYTES || results.is_empty() {
                results.push(item);
            }
            bytes += size;
        }
        n += 1;
        Ok(())
    };
    let stats = query.stream(&c, cache, cancel.clone(), Some(end), false, emit)?;
    ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
    let next = a.offset + results.len() as u64;
    Ok(json!({
        "results": results,
        "next_offset": (n > next).then_some(next),
        "index_generation": revision.generation,
        "index_revision": revision.revision,
        "skipped_files": stats.skipped,
        "timed_out_files": stats.timed_out,
        "search_engine": stats.engine(),
        "elapsed_ms": start.elapsed().as_secs_f64() * 1000.0,
    }))
}
fn send(v: Value) -> Result<()> {
    send_with(v, || {})
}

fn send_with(v: Value, before_newline: impl FnOnce()) -> Result<()> {
    let mut w = io::stdout().lock();
    serde_json::to_writer(&mut w, &v)?;
    before_newline();
    w.write_all(b"\n")?;
    w.flush()?;
    Ok(())
}
fn error(id: &Value, code: i32, msg: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":msg}})
}
type ActiveRequests = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

struct ActiveRequest {
    active: ActiveRequests,
    key: String,
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&self.key);
    }
}

pub fn run(allow_root: Option<SearchRoot>) -> Result<()> {
    let active = Arc::new(Mutex::new(HashMap::new()));
    let cache = Arc::new(SearchCache::new(allow_root)?);
    let closing = Arc::new(AtomicBool::new(false));
    let mut jobs = Vec::new();
    let result = run_session(&active, &cache, &closing, &mut jobs);
    closing.store(true, Ordering::Relaxed);
    cache.pages.clear();
    finish_requests(&active, jobs);
    result
}

fn finish_requests(active: &ActiveRequests, jobs: Vec<JoinHandle<()>>) {
    {
        let requests = active.lock().unwrap_or_else(|err| err.into_inner());
        for flag in requests.values() {
            flag.store(true, Ordering::Relaxed);
        }
    }
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    for job in jobs {
        while !job.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if job.is_finished() {
            let _ = job.join();
        }
    }
    // A parser or a pending stdout write can outlast cooperative cancellation.
    // The stdio process exits after this grace period.
}

#[cfg(test)]
#[test]
fn shutdown_cancels_all_registered_requests_before_waiting() {
    let worker = Arc::new(AtomicBool::new(false));
    let queued = Arc::new(AtomicBool::new(false));
    let active = Arc::new(Mutex::new(HashMap::from([
        ("1".into(), worker.clone()),
        ("2".into(), queued.clone()),
    ])));
    let (done, finished) = mpsc::channel();
    let job = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !worker.load(Ordering::Relaxed) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = done.send(worker.load(Ordering::Relaxed));
    });
    finish_requests(&active, vec![job]);
    assert!(queued.load(Ordering::Relaxed));
    assert_eq!(finished.try_recv(), Ok(true));
}

fn run_session(
    active: &ActiveRequests,
    cache: &Arc<SearchCache>,
    closing: &Arc<AtomicBool>,
    jobs: &mut Vec<JoinHandle<()>>,
) -> Result<()> {
    let mut input = io::stdin().lock();
    let mut frame = Vec::new();
    let mut initialized = false;
    let mut structured = false;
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
                structured = matches!(version, "2025-06-18" | "2025-11-25");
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
            "tools/list" => definitions(structured),
            "tools/call" => {
                jobs.retain(|h| !h.is_finished());
                let key = id.to_string();
                let flag = Arc::new(AtomicBool::new(false));
                let registered = {
                    let mut a = active.lock().unwrap();
                    if a.len() >= 4 || a.contains_key(&key) {
                        false
                    } else {
                        a.insert(key.clone(), flag.clone());
                        true
                    }
                };
                if !registered {
                    send(error(id, -32000, "Server busy or duplicate id"))?;
                    continue;
                }
                let request = ActiveRequest {
                    active: active.clone(),
                    key,
                };
                let response_id = id.clone();
                let p = p.clone();
                let cache = cache.clone();
                let closing = closing.clone();
                match std::thread::Builder::new().spawn(move || {
                    let outcome = catch_unwind(AssertUnwindSafe(|| call(&p, flag, &cache)));
                    if closing.load(Ordering::Relaxed) {
                        return;
                    }
                    let result = match outcome {
                        Ok(Ok(v)) => {
                            let mut response = json!({"content":[{"type":"text","text":v.to_string()}],"isError":false});
                            if structured {
                                response["structuredContent"] = v;
                            }
                            response
                        }
                        Ok(Err(e)) => json!({"content":[{"type":"text","text":format!("{e:#}")}],"isError":true}),
                        Err(_) => json!({"content":[{"type":"text","text":"Search request failed unexpectedly"}],"isError":true}),
                    };
                    let _ = send_with(json!({"jsonrpc":"2.0","id":response_id,"result":result}), || drop(request));
                }) {
                    Ok(job) => jobs.push(job),
                    Err(_) => send(error(id, -32603, "Could not start search worker"))?,
                }
                continue;
            }
            _ => {
                send(error(id, -32601, "Method not found"))?;
                continue;
            }
        };
        send(json!({"jsonrpc":"2.0","id":id,"result":result}))?;
    }
    Ok(())
}
