mod benchmark;
mod config;
mod content;
mod index;
mod mcp;
mod ntfs;
mod rg_cli;
mod search;
mod search_cache;
mod shell;
mod tray;
mod ui;
mod watcher;
slint::include_modules!();
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use windows_sys::Win32::{
    Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType},
    System::Console::*,
    UI::WindowsAndMessaging::*,
};
const HELP:&str="rsl — Fast file search. Minimal memory. Powered by Rust.
rsl [--tray | --ui] [--data-dir DIRECTORY]
rsl --search-folder DIRECTORY  Open the search window scoped to a folder
rsl --search QUERY [--folder DIRECTORY] [--limit N] [--json] [--diagnostics] [--case] [--word] [--regex] [--path] [--sort name|path|size|date|relevance] [--desc]
rsl --reindex [--root PATH ...] [--scan mft|directory] | --compact-index | --indexer | --status | --quit
rsl --content TEXT [--rg [-F] [-C NUM] [-g GLOB ...]] [--ignore-case] [--word] [--global] [--folder DIRECTORY] [--types text|office|pdf|all] [--ext txt;md] [--limit N] [--json] [--diagnostics]
rsl TEXT                             Same as --content TEXT --rg
rsl --install-service | --uninstall-service
rsl --indexer                  One-shot elevated NTFS indexing
rsl --service                  Service Control Manager entry point
rsl --mcp [--allow-root PATH]   Local stdio MCP server, optionally scoped to one directory
rsl --licenses NEW.zip         Extract distribution notices
rsl --benchmark [COUNT] [--mmap]   Synthetic disk-backed index, JSON Lines
rsl --version

Search syntax (--search and the GUI search field)
  report                     Filename contains report
  *.pdf  ext:pdf             PDF files
  ext:jpg;png;webp           Any listed extension
  file:  folder:             Files only, folders only
  ㅎㄱ  initial:ㅎㄱ          Match consecutive Hangul initials, such as 한글
  path:\"My Documents\"        Path contains the quoted text
  drive:D                    Entries on drive D
  size:1MB..10MB             Size range in bytes or binary units (KB, MB, GB, TB)
  tip.txt dm:2026-01-01..2026-10-12   Modification range including both local dates
  dc:2026-01 dm:thisyear     Created in January 2026 and modified this year
  dm:>=2026-01-01            Date comparisons use <, <=, =, !=, >= and >
  da:yesterday               Last access date, read from disk
  parent:\"D:\\Projects\"       Direct children. Use ancestor: for all descendants
  attr:hs                    Both Windows Hidden and System attributes
  width:1920..3840           Image width reported by Windows file properties
  file: ext:txt content:\"release notes\"   Search within indexed text files
  whole:tip.txt              Match the full filename
  case:stem:Readme           Match the filename stem with case sensitivity
  regex:^tip[0-9]+[.]txt$    Apply a regular expression to a single term
  report draft               Space-separated terms use AND
  report <draft|final>       Group terms with < >. | is evaluated before spaces
  !draft  NOT draft          Excludes the term
  \"exact phrase\"             Double quotes keep words with spaces together
Regex mode (--regex) treats the whole query as one regular expression.
Use --content TEXT for a literal search inside files.
Content searches use --types all by default and stay inside the current directory.
Add --global to search the whole index, or pass --folder DIRECTORY to search another directory.
Add --rg to search each line with a regular expression and print each path above its numbered matching lines.
Scoped --rg searches walk the folder directly when it is outside the index. Both use .gitignore.
Pass -F or --fixed-strings with --rg to match the pattern as a literal string.
Pass -C NUM or --context NUM for lines before and after each match.
Pass -g GLOB or --glob GLOB to include paths, or -g '!GLOB' to exclude them. Repeat as needed.
Long lines keep 100 characters on either side of the match; omitted text appears as ...
PDF matches show page numbers instead of line numbers.
On a terminal, rg output colors the path, line numbers, and matched text.
rg mode ignores case by default like --content. Use --case for a case-sensitive match.";
fn run(mut args: Vec<OsString>) -> Result<()> {
    // Set the portable data root before starting any threads.
    if let Some(i) = args.iter().position(|v| v == "--data-dir") {
        ensure!(i + 1 < args.len(), "Expected a data directory");
        let p = std::path::absolute(PathBuf::from(&args[i + 1]))?;
        unsafe {
            std::env::set_var("RSEEKLITE_HOME", p);
        }
        args.drain(i..i + 2);
    }
    // Accept rg options before the pattern as well as after it.
    let mut leading = 0;
    while leading < args.len() {
        leading += match args[leading].to_str() {
            Some("-C" | "--context" | "-g" | "--glob") if leading + 1 < args.len() => 2,
            Some("-F" | "--fixed-strings" | "--rg") => 1,
            _ => break,
        };
    }
    if leading > 0
        && args
            .get(leading)
            .and_then(|arg| arg.to_str())
            .is_some_and(|arg| {
                matches!(arg, "--content" | "--search")
                    || (!arg.is_empty() && !arg.starts_with('-'))
            })
    {
        args.rotate_left(leading);
    }
    // `rsl TEXT` is the same as `rsl --content TEXT --rg`.
    if let Some(first) = args.first().and_then(|value| value.to_str())
        && !first.is_empty()
        && !first.starts_with('-')
    {
        args.insert(0, "--content".into());
        args.push("--rg".into());
    }
    let cmd = args.first().and_then(|a| a.to_str()).unwrap_or("");
    if !matches!(
        cmd,
        "--volume-broker"
            | "--service"
            | "--install-service"
            | "--uninstall-service"
            | "--indexer"
            | "--version"
            | "--help"
            | "-h"
            | "--licenses"
    ) {
        index::temp_dir()?;
    }
    match cmd {
        "--install-service" | "--uninstall-service" => {
            ntfs::service::install(cmd == "--uninstall-service")?
        }
        "--service" => ntfs::service::run()?,
        "--volume-broker" => ntfs::service::temporary_server(
            args.get(1)
                .context("Missing client PID")?
                .to_string_lossy()
                .parse()?,
        )?,
        "--indexer" => {
            if tray::signal("fast")? {
                println!("NTFS indexing requested from the running tray host.");
                return Ok(());
            }
            let _broker = if ntfs::service::elevated()? {
                ntfs::restricted_helper()?;
                None
            } else if ntfs::service::available() {
                None
            } else {
                Some(ntfs::service::TemporaryBroker::start()?)
            };
            index::temp_dir()?;
            let c = config::Config::load()?;
            watcher::status("Indexing NTFS");
            let result = index::rebuild(&c, ntfs::ScanMethod::Mft, |n| {
                watcher::status(&format!("Indexing {n}"))
            });
            match &result {
                Ok(_) => {
                    watcher::status("Ready");
                    watcher::index_changed();
                }
                Err(e) => watcher::status(&format!("Error: {e:#}")),
            };
            result?;
        }
        "" | "--tray" | "--ui" | "--search-folder" => {
            ensure!(
                !ntfs::service::elevated()?,
                "Start the search UI as a standard user."
            );
            if cmd == "--search-folder" {
                let [_, folder] = args.as_slice() else {
                    bail!("--search-folder requires one directory");
                };
                let folder = std::path::absolute(folder)?;
                tray::queue_folder(&index::scratch()?, &folder)?;
                return tray::run(true);
            }
            let c = config::Config::load()?;
            tray::run(cmd == "--ui" || (cmd.is_empty() && !c.start_hidden))?
        }
        "--ui-child" => {
            ensure!(!ntfs::service::elevated()?, "Standard user required");
            ui::run(None)?;
        }
        "--benchmark-ui" => ui::run(Some(
            args.get(1)
                .context("Specify hide, recreate or exit")?
                .to_string_lossy()
                .into_owned(),
        ))?,
        "--licenses" => {
            let dest = args.get(1).context("Specify an output ZIP path")?;
            let mut f = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(dest)?;
            f.write_all(include_bytes!("../assets/third-party.zip"))?;
        }
        "--hide" => {
            tray::signal("hide")?;
        }
        "--mcp" => {
            let root = match &args[1..] {
                [] => None,
                [flag, root] if flag == "--allow-root" => {
                    Some(content::SearchRoot::new(std::path::Path::new(root))?)
                }
                _ => bail!("Expected --mcp [--allow-root DIRECTORY]"),
            };
            mcp::run(root)?;
        }
        "--quit" => tray::quit()?,
        "--help" | "-h" => println!("{HELP}"),
        "--version" => println!("RSeekLite {}", env!("CARGO_PKG_VERSION")),
        "--benchmark" => {
            let (values, mmap) = if args.last().is_some_and(|arg| arg == "--mmap") {
                (&args[1..args.len() - 1], true)
            } else {
                (&args[1..], false)
            };
            ensure!(values.len() <= 1, "Expected --benchmark [COUNT] [--mmap]");
            let count = values
                .first()
                .map(|v| v.to_string_lossy().parse())
                .transpose()?;
            benchmark::run(count.unwrap_or(100000), mmap)?;
        }
        "--reindex" => {
            let mut c = config::Config::load()?;
            let mut roots = vec![];
            let mut method = ntfs::ScanMethod::Directory;
            let mut rest = args[1..].iter();
            while let Some(k) = rest.next() {
                if k == "--root" {
                    roots.push(std::path::absolute(
                        rest.next().context("--root requires a directory")?,
                    )?);
                } else if k == "--scan" {
                    method = match rest.next().and_then(|v| v.to_str()) {
                        Some("mft") => ntfs::ScanMethod::Mft,
                        Some("directory") => ntfs::ScanMethod::Directory,
                        _ => anyhow::bail!("--scan requires mft or directory"),
                    };
                } else {
                    anyhow::bail!("Unknown indexing option");
                }
            }
            if !roots.is_empty() {
                c.roots = roots;
                c.all_drives = false;
                c.resolve()?;
                c.save()?;
            }
            if args.len() == 1 && tray::signal("rebuild")? {
                println!("{}", serde_json::json!({"queued":true}));
                return Ok(());
            }
            let n = index::rebuild(&c, method, |_| {})?;
            watcher::status("Ready");
            watcher::index_changed();
            if !args[1..].is_empty() {
                tray::signal("reload")?;
            }
            println!(
                "{}",
                serde_json::json!({"indexed":n,"database":index::active(&c)?})
            );
        }
        "--status" => {
            let c = config::Config::load()?;
            let (path, db) = index::active_reader(&c)?;
            let count: i64 = db.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
            println!(
                "{}",
                serde_json::json!({"records":count,"version":index::VERSION,"database":path,"roots":c.targets,"ntfs_service":ntfs::service::available(),"index_sources":index::sources(&db)?,"journal_volumes":db.query_row("SELECT count(*) FROM volume",[],|r|r.get::<_,i64>(0))?,"engine":std::fs::read_to_string(config::home()?.join("engine.txt")).unwrap_or_default()})
            );
        }
        "--compact-index" => {
            ensure!(args.len() == 1, "Unknown index compaction option");
            let c = config::Config::load()?;
            let (path, before_bytes, after_bytes) = index::compact(&c)?;
            watcher::index_changed();
            if let Err(error) = search_cache::prepare(&c, path.clone()) {
                eprintln!("Could not prepare search cache: {error:#}");
            }
            println!(
                "{}",
                serde_json::json!({"database":path,"before_bytes":before_bytes,"after_bytes":after_bytes})
            );
        }
        "--search" | "--content" => {
            let first_arg = args
                .get(1)
                .context("Expected a search expression")?
                .to_string_lossy();
            let q = if cmd == "--content" { "" } else { &first_arg };
            let mut body = content::Request {
                types: content::DEFAULT_PRESET.into(),
                ..Default::default()
            };
            let mut has_content = cmd == "--content";
            let mut rg = false;
            let mut rg_context = None;
            let mut rg_globs = Vec::new();
            let mut fixed = false;
            let mut body_case = None;
            if cmd == "--content" {
                body.text = first_arg.to_string();
            }
            let mut opt = search::Options::default();
            let mut limit = None;
            let mut json = false;
            let mut diagnostics = false;
            let mut global = false;
            let mut rest = args[2..].iter();
            while let Some(k) = rest.next() {
                match k.to_str().unwrap_or("") {
                    "--content" => {
                        has_content = true;
                        body.text = rest
                            .next()
                            .context("Expected content text")?
                            .to_string_lossy()
                            .into_owned()
                    }
                    "--types" => {
                        body.types = rest
                            .next()
                            .context("Expected file type preset")?
                            .to_string_lossy()
                            .into_owned()
                    }
                    "--ext" => {
                        body.types = "custom".into();
                        body.extensions = rest
                            .next()
                            .context("Expected extensions")?
                            .to_string_lossy()
                            .into_owned();
                    }
                    "--limit" => {
                        limit = Some(
                            rest.next()
                                .context("Expected a limit")?
                                .to_string_lossy()
                                .parse()?,
                        )
                    }
                    "--json" => json = true,
                    "--diagnostics" => diagnostics = true,
                    "--global" => global = true,
                    "--rg" => rg = true,
                    "-C" | "--context" => {
                        rg_context = Some(
                            rest.next()
                                .and_then(|value| value.to_str())
                                .context("-C requires a nonnegative line count")?
                                .parse::<usize>()
                                .context("-C requires a nonnegative line count")?,
                        );
                    }
                    "-g" | "--glob" => {
                        rg_globs.push(
                            rest.next()
                                .and_then(|value| value.to_str())
                                .filter(|value| !value.is_empty())
                                .context("-g requires a glob")?
                                .to_owned(),
                        );
                    }
                    "-F" | "--fixed-strings" => fixed = true,
                    "--case" => {
                        opt.case = true;
                        body_case = Some(true);
                    }
                    "--ignore-case" | "-i" => {
                        opt.case = false;
                        body_case = Some(false);
                    }
                    "--word" => opt.word = true,
                    "--regex" => opt.regex = true,
                    "--path" => opt.path = true,
                    "--folder" => {
                        opt.folder = Some(std::path::absolute(
                            rest.next().context("--folder requires a directory")?,
                        )?)
                    }
                    "--desc" => opt.desc = true,
                    "--sort" => {
                        opt.sort = rest
                            .next()
                            .context("Expected a sort column")?
                            .to_string_lossy()
                            .into_owned()
                    }
                    _ => bail!("Unknown search option: {k:?}"),
                }
            }
            ensure!(!rg || has_content, "--rg requires --content PATTERN");
            ensure!(
                rg || (rg_context.is_none() && rg_globs.is_empty()),
                "-C and -g require --rg"
            );
            ensure!(
                !global || opt.folder.is_none(),
                "--folder and --global cannot be combined"
            );
            if has_content && !global && opt.folder.is_none() {
                // Stay inside the current directory like rg unless --folder widens the scope.
                opt.folder = Some(std::env::current_dir()?);
                opt.folder_implicit = true;
            }
            // Rg mode shares --content's case default so both modes return the same files.
            let rg_case = body_case.unwrap_or(opt.case);
            let matcher = (rg && !json)
                .then(|| {
                    if fixed {
                        content::Filter::new(&body.text, rg_case, opt.word, 0)
                    } else {
                        content::Filter::rg(&body.text, rg_case, opt.word, 0)
                    }
                })
                .transpose()?;
            let color = matcher.is_some() && color_stdout();
            if has_content {
                body.rg_case = (rg && !fixed).then_some(rg_case);
                opt.content = Some(search::ContentSearch::Preset(body));
            }
            let c = config::Config::load()?;
            let started = std::time::Instant::now();
            opt.document_timeout_seconds = Some(c.document_timeout_seconds);
            opt.document_cache_mib = Some(c.document_cache_mib());
            let mut rg_paths = rg
                .then(|| rg_cli::Paths::new(&rg_globs, opt.folder.as_deref()))
                .transpose()?;
            let indexed = index::active_reader(&c);
            let (path, db, skipped_dirs) =
                if let Some((paths, folder)) = rg_paths.as_mut().zip(opt.folder.as_deref()) {
                    let covered = match &indexed {
                        Ok((_, db)) => {
                            db.execute_batch("BEGIN")?;
                            index::scope_roots(db, folder)?
                                .iter()
                                .any(|&(_, nested)| !nested)
                        }
                        Err(_) => false,
                    };
                    if covered {
                        let (path, db) = indexed?;
                        (Some(path), db, 0)
                    } else {
                        drop(indexed);
                        let (db, skipped_dirs) = rg_cli::walk(folder, paths, &c)?;
                        (None, db, skipped_dirs)
                    }
                } else {
                    let (path, db) = indexed?;
                    (Some(path), db, 0)
                };
            if db.is_autocommit() {
                db.execute_batch("BEGIN")?;
            }
            if global && let Some(paths) = &mut rg_paths {
                paths.set_index_roots(&db)?;
            }
            if !rg
                && opt.folder_implicit
                && let Some(folder) = &opt.folder
                && index::scope_roots(&db, folder)?.is_empty()
            {
                eprintln!(
                    "No indexed files under {}. Pass --folder to search elsewhere.",
                    folder.display()
                );
            }
            let mut w = io::BufWriter::new(io::stdout().lock());
            let mut first = true;
            let on_disk = path.is_none();
            let view = path.and_then(|path| {
                let query = search_cache::Names::query(q, &opt)?;
                Some((search_cache::Cache::new(path).saved_view(&db, &c)?, query))
            });
            let cancel = Arc::default();
            let plan = if view.is_none() {
                Some(search::plan_cancellable(&db, q, &opt, limit, &cancel)?)
            } else {
                None
            };
            if json {
                w.write_all(b"[")?;
            }
            let mut parents = HashMap::new();
            let mut first_block = true;
            let mut first_match = None;
            let mut emit = |id, lines: Option<content::LineMatches>| {
                if diagnostics && first_match.is_none() {
                    first_match = Some(started.elapsed().as_secs_f64() * 1000.0);
                }
                // Bound memory when streaming matches from many unrelated directories.
                if parents.len() >= 1024 {
                    parents.clear();
                }
                if json {
                    let h = search::page_hit(&db, id, &mut parents)?;
                    if !first {
                        w.write_all(b",")?;
                    }
                    first = false;
                    serde_json::to_writer(&mut w, &h.json_with_matches(lines))?;
                } else {
                    let path = search::page_path(&db, id, &mut parents)?;
                    match &lines {
                        Some(lines) if !lines.lines.is_empty() => {
                            if first_block {
                                first_block = false;
                            } else {
                                w.write_all(b"\n")?;
                            }
                            write_matches(
                                &mut w,
                                &path,
                                lines,
                                matcher.as_ref(),
                                color,
                                rg_context.unwrap_or(0) > 0,
                            )?;
                        }
                        Some(_) => {}
                        None => writeln!(w, "{}", path.display())?,
                    }
                }
                Ok(())
            };
            let cached = if let Some((view, parsed)) = view {
                view.stream(&db, &parsed, &opt, &cancel, 48, limit, |id| emit(id, None))?
            } else {
                false
            };
            let stats = if cached {
                search::SearchStats {
                    mapped: true,
                    ..Default::default()
                }
            } else {
                let plan = match plan {
                    Some(plan) => plan,
                    None => search::plan_cancellable(&db, q, &opt, limit, &cancel)?,
                };
                if let Some(paths) = &mut rg_paths {
                    search::stream_lines(
                        &db,
                        &plan,
                        cancel,
                        content::LineLimits {
                            context: rg_context.unwrap_or(0),
                            ..content::LineLimits::UNLIMITED
                        },
                        &mut |path| on_disk || paths.accepts_indexed(path),
                        |id, lines| emit(id, Some(lines)),
                    )?
                } else {
                    search::stream(&db, &plan, cancel, |id| emit(id, None))?.3
                }
            };
            if json {
                w.write_all(b"]\n")?
            }
            w.flush()?;
            if diagnostics {
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "search_engine": if on_disk { "filesystem" } else { stats.engine() },
                        "first_match_ms": first_match,
                        "elapsed_ms": started.elapsed().as_secs_f64() * 1000.0,
                        "skipped_files": stats.skipped,
                        "timed_out_files": stats.timed_out,
                        "skipped_directories": skipped_dirs,
                    })
                );
            } else {
                let other = stats.skipped - stats.timed_out;
                if other > 0 {
                    eprintln!("Skipped {other} unreadable or unsupported files");
                }
                if stats.timed_out > 0 {
                    eprintln!("Skipped {} files after parser timeout", stats.timed_out);
                }
                if skipped_dirs > 0 {
                    eprintln!("Skipped {skipped_dirs} unreadable directories");
                }
            }
        }
        _ => bail!("Unknown option. {HELP}"),
    }
    Ok(())
}

const MATCH_CONTEXT: usize = 100;

/// PDF matches report a page number instead of a text line.
fn match_location(line: &content::MatchLine) -> String {
    match line.page {
        Some(page) => format!("page {page}"),
        None => line.line_number.to_string(),
    }
}

/// Print one file's matches with rg's heading layout: the path once, then the
/// numbered lines. Long lines keep 100 characters on either side of the match.
fn write_matches(
    out: &mut impl Write,
    path: &Path,
    lines: &content::LineMatches,
    matcher: Option<&content::Filter>,
    color: bool,
    context: bool,
) -> io::Result<()> {
    if color {
        writeln!(out, "\x1b[96m{}\x1b[0m", path.display())?;
    } else {
        writeln!(out, "{}", path.display())?;
    }
    let mut previous = None;
    for line in &lines.lines {
        if context && previous.is_some_and(|n| line.line_number > n + 1) {
            writeln!(out, "--")?;
        }
        previous = Some(line.line_number);
        if line.is_context {
            let suffix = if line.truncated { "…" } else { "" };
            let label = match_location(line);
            if color {
                writeln!(out, "\x1b[32m{label}\x1b[0m-{}{suffix}", line.text)?;
            } else {
                writeln!(out, "{label}-{}{suffix}", line.text)?;
            }
            continue;
        }
        let Some(matcher) = matcher else {
            let suffix = if line.truncated { "…" } else { "" };
            writeln!(out, "{}:{}{suffix}", match_location(line), line.text)?;
            continue;
        };
        let mut ranges = matcher.match_ranges(&line.text);
        ranges.retain(|range| {
            line.text.is_char_boundary(range.start) && line.text.is_char_boundary(range.end)
        });
        let (start, end) = match_window(&line.text, &ranges);
        let label = match_location(line);
        if color {
            write!(out, "\x1b[32m{label}\x1b[0m:")?;
        } else {
            write!(out, "{label}:")?;
        }
        if start > 0 {
            write!(out, "...")?;
        }
        let mut at = start;
        for range in ranges
            .iter()
            .filter(|range| range.start >= start && range.end <= end)
        {
            write!(out, "{}", &line.text[at..range.start])?;
            if color {
                write!(out, "\x1b[1;31m{}\x1b[0m", &line.text[range.clone()])?;
            } else {
                write!(out, "{}", &line.text[range.clone()])?;
            }
            at = range.end;
        }
        write!(out, "{}", &line.text[at..end])?;
        if end < line.text.len() {
            writeln!(out, "...")?;
        } else if line.truncated {
            writeln!(out, "…")?;
        } else {
            writeln!(out)?;
        }
    }
    Ok(())
}

/// Keep the first match and 100 characters on either side of it.
fn match_window(text: &str, ranges: &[std::ops::Range<usize>]) -> (usize, usize) {
    let Some(first) = ranges.first() else {
        return (0, text.len());
    };
    let start = text[..first.start]
        .char_indices()
        .rev()
        .nth(MATCH_CONTEXT - 1)
        .map_or(0, |(index, _)| index);
    let end = text[first.end..]
        .char_indices()
        .nth(MATCH_CONTEXT)
        .map_or(text.len(), |(index, _)| first.end + index);
    (start, end)
}

/// Report whether ANSI colors can be written to the attached console.
fn color_stdout() -> bool {
    let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
    if no_color || !io::stdout().is_terminal() {
        return false;
    }
    // Windows consoles need virtual terminal processing before they read escapes.
    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0;
        GetConsoleMode(handle, &mut mode) != 0
            && (mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0
                || SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0)
    }
}

fn attach_cli_console() {
    let streams = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
    unsafe {
        let inherited = streams.map(|stream| {
            let handle = GetStdHandle(stream);
            (GetFileType(handle) != FILE_TYPE_UNKNOWN).then_some(handle)
        });
        if inherited.iter().all(Option::is_some) || AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        // Attaching can replace existing handles. Keep the shell's pipes and files.
        for (stream, handle) in streams.into_iter().zip(inherited) {
            if let Some(handle) = handle {
                SetStdHandle(stream, handle);
            }
        }
    }
}

pub fn launch() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let [command, ext] = args.as_slice()
        && command == "--document-worker"
    {
        if ext.to_str().is_none_or(|ext| content::run_worker(ext).is_err()) {
            std::process::exit(1);
        }
        return;
    }
    let command = match args.as_slice() {
        [option, _, rest @ ..] if option == "--data-dir" => rest.first(),
        _ => args.first(),
    };
    let gui = command.is_none_or(|arg| {
        matches!(
            arg.to_str(),
            Some("" | "--ui" | "--ui-child" | "--tray" | "--search-folder")
        )
    });
    if !gui {
        attach_cli_console();
    }
    if let Err(e) = run(args) {
        let msg = format!("{e:#}");
        if gui {
            unsafe {
                MessageBoxW(
                    std::ptr::null_mut(),
                    tray::wide(&msg).as_ptr(),
                    tray::wide("RSeekLite").as_ptr(),
                    MB_ICONERROR,
                );
            }
        } else {
            eprintln!("{msg}");
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod invariants;
