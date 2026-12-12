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
    Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, FILE_TYPE_UNKNOWN, GetFileType},
    System::Console::*,
    UI::WindowsAndMessaging::*,
};
const HELP:&str="rsl — Fast file search. Minimal memory. Powered by Rust.
rsl [--tray | --ui] [--data-dir DIRECTORY]
rsl --search-folder DIRECTORY  Open the search window scoped to a folder
rsl --search QUERY [--folder DIRECTORY] [--limit N] [--json] [--diagnostics] [--case] [--word] [--regex] [--path] [--sort name|path|size|date|relevance] [--desc]
rsl --reindex [--root PATH ...] [--scan mft|directory] | --compact-index | --indexer | --status | --quit
rsl --content TEXT [--regex] [--rg [-q] [-F] [-w] [-l|-c] [-v] [-o] [-C NUM] [-A NUM] [-B NUM] [-g GLOB ...] [--hidden] [--no-ignore]] [--ignore-case] [--word] [--global] [--folder DIRECTORY] [--types text|office|pdf|all] [--ext txt;md] [--limit N] [--json] [--diagnostics]
rsl TEXT [PATH ...] [-i|-s|-S] [-q]  Same as --content TEXT --rg [PATH ...]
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
Regex mode (--regex) treats the search expression as a regular expression.
Use --content TEXT for a literal search inside files.
Content searches use --types all by default and stay inside the current directory.
Add --global to search the whole index, or pass --folder DIRECTORY to search another directory.
Add --rg to search each line with a regular expression and print each path above its numbered matching lines.
Pass files or directories after the pattern, or - to search standard input.
Without a path, rg mode searches piped or redirected input, otherwise the current folder.
Use -q or --quiet to stop at the first match without writing to stdout.
Search exit codes are 0 for a match, 1 for no match, and 2 for an error.
In rg mode, an implicit current-folder search with no files to scan exits with 2.
Scoped --rg searches walk folders outside the index in parallel.
Pass --hidden to include hidden entries and --no-ignore to disable ignore files.
Pass -w for whole words, -v for nonmatching lines, or -o for individual matches.
Pass -l for paths only or -c for per-file counts.
Pass -F or --fixed-strings with --rg to match the pattern as a literal string.
Pass -C NUM for surrounding lines, -B NUM for lines before, or -A NUM for lines after.
Pass -g GLOB or --glob GLOB to include paths, or -g '!GLOB' to exclude them. Repeat as needed.
Long lines keep 100 characters on either side of the match; omitted text appears as ...
PDF matches show page numbers instead of line numbers.
On a terminal, rg output colors the path, line numbers, and matched text.
rg mode ignores case by default like --content. Use -s or --case-sensitive to match case.
Use -S or --smart-case to match case when the pattern contains uppercase literals.";
fn normalize_search_args(args: &mut Vec<OsString>) {
    // Accept rg options before the pattern as well as after it.
    let mut leading = 0;
    while leading < args.len() {
        leading += match args[leading].to_str() {
            Some(
                "-C" | "--context" | "-A" | "--after-context" | "-B" | "--before-context" | "-g"
                | "--glob" | "--folder" | "--limit" | "--sort" | "--types" | "--ext",
            ) if leading + 1 < args.len() => 2,
            Some(
                "-F"
                | "--fixed-strings"
                | "--rg"
                | "--regex"
                | "-q"
                | "--quiet"
                | "-i"
                | "--ignore-case"
                | "--case"
                | "-s"
                | "--case-sensitive"
                | "-S"
                | "--smart-case"
                | "-w"
                | "--word"
                | "--word-regexp"
                | "-v"
                | "--invert-match"
                | "-l"
                | "--files-with-matches"
                | "-c"
                | "--count"
                | "-o"
                | "--only-matching"
                | "--hidden"
                | "--no-ignore"
                | "--json"
                | "--diagnostics"
                | "--global"
                | "--desc",
            ) => 1,
            Some(value) if rg_cli::attached_option(value).is_some() => 1,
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
        let command_len = if args[leading] == "--content" || args[leading] == "--search" {
            2
        } else {
            1
        };
        if args.len() >= leading + command_len {
            args[..leading + command_len].rotate_left(leading);
        }
    }
    // `rsl TEXT` is the same as `rsl --content TEXT --rg`.
    let shorthand = args
        .first()
        .and_then(|value| value.to_str())
        .is_some_and(|first| !first.is_empty() && !first.starts_with('-'));
    if shorthand {
        args.insert(0, "--content".into());
        args.insert(2, "--rg".into());
    }
}

fn run(mut args: Vec<OsString>) -> Result<i32> {
    // Set the portable data root before starting any threads.
    if let Some(i) = args.iter().position(|v| v == "--data-dir") {
        let dir = args.get(i + 1).context("Expected a data directory")?;
        let path = std::path::absolute(dir)?;
        unsafe { std::env::set_var("RSEEKLITE_HOME", path) };
        args.drain(i..i + 2);
    }
    normalize_search_args(&mut args);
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
            | "--content"
            | "--search"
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
                return Ok(0);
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
                return tray::run(true).map(|()| 0);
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
                return Ok(0);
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
            let mut flags = rg_cli::Flags::default();
            let mut inputs = Vec::new();
            let mut fixed = false;
            let mut smart_case = false;
            if cmd == "--content" {
                body.text = first_arg.to_string();
            }
            let mut opt = search::Options::default();
            let mut limit: Option<u64> = None;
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
                    flag @ ("-C" | "--context" | "-A" | "--after-context" | "-B"
                    | "--before-context" | "-g" | "--glob") => {
                        let value = rest
                            .next()
                            .and_then(|v| v.to_str())
                            .with_context(|| format!("{flag} requires a value"))?;
                        flags.set_value(flag, value)?;
                    }
                    value if let Some((flag, value)) = rg_cli::attached_option(value) => {
                        flags.set_value(flag, value)?;
                    }
                    "-l" | "--files-with-matches" => flags.output = rg_cli::Output::Paths,
                    "-c" | "--count" => flags.output = rg_cli::Output::Count,
                    "-q" | "--quiet" => flags.quiet = true,
                    "-v" | "--invert-match" => flags.invert = true,
                    "-o" | "--only-matching" => flags.only_matching = true,
                    "--no-ignore" => flags.no_ignore = true,
                    "--hidden" => flags.hidden = true,
                    "-F" | "--fixed-strings" => fixed = true,
                    "--case" | "-s" | "--case-sensitive" => {
                        opt.case = true;
                        smart_case = false;
                    }
                    "--ignore-case" | "-i" => {
                        opt.case = false;
                        smart_case = false;
                    }
                    "-S" | "--smart-case" => smart_case = true,
                    "--word" | "-w" | "--word-regexp" => opt.word = true,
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
                    "--" => {
                        inputs.extend(rest.map(PathBuf::from));
                        break;
                    }
                    "-" => inputs.push(PathBuf::from(k)),
                    _ if !k.as_encoded_bytes().starts_with(b"-") => inputs.push(PathBuf::from(k)),
                    _ => bail!("Unknown search option: {k:?}"),
                }
            }
            ensure!(!rg || has_content, "--rg requires --content PATTERN");
            ensure!(
                rg || (!flags.active() && !smart_case && inputs.is_empty()),
                "These search options and positional paths require --rg"
            );
            ensure!(
                !global || (opt.folder.is_none() && inputs.is_empty()),
                "--global cannot be combined with --folder or positional paths"
            );
            if smart_case {
                opt.case = rg_cli::smart_case(&body.text, fixed)?;
            }
            // With --search, --regex applies to the filename query only.
            let content_regex = rg || (cmd == "--content" && opt.regex);
            body.rg_case = (content_regex && !fixed).then_some(opt.case);
            if flags.quiet {
                limit = Some(limit.unwrap_or(1).min(1));
            }
            let stdin = inputs.iter().any(|p| p == Path::new("-"));
            if stdin
                || (rg
                    && cmd == "--content"
                    && !global
                    && opt.folder.is_none()
                    && inputs.is_empty()
                    && redirected_stdin())
            {
                ensure!(
                    cmd == "--content" && opt.folder.is_none() && inputs.len() <= 1,
                    "Standard input requires a standalone pattern without file paths or --search"
                );
                body.scope()?;
                flags.validate_stdin(&opt.sort)?;
                let filter = body.filter(opt.case, opt.word, 0)?;
                return rg_cli::search_stdin(&filter, &flags, limit, json, diagnostics);
            }
            index::temp_dir()?;
            let mut input_error = false;
            if let Some(folder) = &opt.folder {
                ensure!(folder.is_dir(), "{} is not a directory", folder.display());
            }
            if !inputs.is_empty() {
                if let Some(folder) = &opt.folder {
                    inputs.insert(0, folder.clone());
                }
                (inputs, input_error) = rg_cli::resolve_inputs(inputs)?;
                if inputs.is_empty() {
                    return Ok(2);
                }
                opt.folder = inputs.first().cloned();
            }
            if has_content && !global && opt.folder.is_none() {
                // Stay inside the current directory like rg unless --folder widens the scope.
                opt.folder = Some(std::env::current_dir()?);
                opt.folder_implicit = true;
            }
            if rg
                && inputs.is_empty()
                && let Some(folder) = &opt.folder
            {
                inputs.push(folder.clone());
            }
            let matcher = (rg && !json && !flags.quiet)
                .then(|| body.filter(opt.case, opt.word, 0))
                .transpose()?;
            let color = matcher.is_some() && color_stdout();
            if has_content {
                opt.content = Some(search::ContentSearch::Preset(body));
            }
            let c = config::Config::load()?;
            let started = std::time::Instant::now();
            opt.document_timeout_seconds = Some(c.document_timeout_seconds);
            opt.document_cache_mib = Some(c.document_cache_mib());
            let indexed = index::active_reader(&c);
            let direct = if !inputs.is_empty() {
                match &indexed {
                    Ok((_, db)) => {
                        db.execute_batch("BEGIN")?;
                        let mut covered = true;
                        for input in &inputs {
                            if !index::scope_roots(db, input)?
                                .iter()
                                .any(|&(_, nested)| !nested)
                            {
                                covered = false;
                                break;
                            }
                        }
                        !covered
                    }
                    Err(_) => true,
                }
            } else {
                false
            };
            let limits = flags.limits();
            let mut w = io::BufWriter::new(io::stdout().lock());
            let mut matched = false;
            let mut first_match = None;
            let mut emit = |path: &Path,
                            hit: Option<&search::Hit>,
                            lines: Option<content::LineMatches>|
             -> Result<()> {
                if diagnostics && first_match.is_none() {
                    first_match = Some(started.elapsed().as_secs_f64() * 1000.0);
                }
                if flags.quiet {
                    matched = true;
                    return Ok(());
                }
                if json {
                    let h = hit.context("Missing file metadata")?;
                    w.write_all(if matched { b"," } else { b"[" })?;
                    let value = match flags.output {
                        rg_cli::Output::Paths => h.json(),
                        rg_cli::Output::Count => {
                            let mut value = h.json();
                            value["match_count"] = serde_json::json!(lines.as_ref().unwrap().count);
                            value
                        }
                        rg_cli::Output::Lines => h.json_with_matches(lines),
                    };
                    serde_json::to_writer(&mut w, &value)?;
                } else {
                    match (&lines, flags.output) {
                        (Some(lines), rg_cli::Output::Count) => {
                            writeln!(w, "{}:{}", path.display(), lines.count)?
                        }
                        (Some(lines), rg_cli::Output::Lines) => {
                            if matched {
                                w.write_all(b"\n")?;
                            }
                            write_matches(&mut w, path, lines, matcher.as_ref(), color, limits)?;
                        }
                        _ => writeln!(w, "{}", path.display())?,
                    }
                }
                if direct {
                    w.flush()?;
                }
                matched = true;
                Ok(())
            };
            let (stats, skipped_dirs) =
                if direct && q.is_empty() && opt.sort.is_empty() && !opt.desc {
                    drop(indexed);
                    rg_cli::stream(&inputs, &flags, &c, &opt, limit, |hit, lines| {
                        emit(&hit.path, Some(&hit), Some(lines))
                    })?
                } else {
                    let (path, db, skipped_dirs, skipped_files) = if direct {
                        drop(indexed);
                        let (db, dirs, files) = rg_cli::snapshot(&inputs, &flags, &c)?;
                        (None, db, dirs, files)
                    } else {
                        let (path, db) = indexed?;
                        (Some(path), db, 0, 0)
                    };
                    if db.is_autocommit() {
                        db.execute_batch("BEGIN")?;
                    }
                    opt.rg_directories = rg;
                    let mut paths = if rg && !direct {
                        Some(rg_cli::IndexPaths::prepare(&db, &inputs, &flags)?)
                    } else {
                        None
                    };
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
                    let view = path.and_then(|path| {
                        let query = search_cache::Names::query(q, &opt)?;
                        Some((search_cache::Cache::new(path).saved_view(&db, &c)?, query))
                    });
                    let cancel = Arc::default();
                    let mut parents = HashMap::new();
                    let mut indexed_hit = |id, lines| {
                        if flags.quiet {
                            return emit(Path::new(""), None, lines);
                        }
                        if parents.len() >= 1024 {
                            parents.clear();
                        }
                        if json {
                            let hit = search::page_hit(&db, id, &mut parents)?;
                            emit(&hit.path, Some(&hit), lines)
                        } else {
                            emit(&search::page_path(&db, id, &mut parents)?, None, lines)
                        }
                    };
                    let cached = if let Some((view, parsed)) = view {
                        view.stream(&db, &parsed, &opt, &cancel, 48, limit, |id| {
                            indexed_hit(id, None)
                        })?
                    } else {
                        false
                    };
                    let mut stats = if cached {
                        search::SearchStats {
                            mapped: true,
                            ..Default::default()
                        }
                    } else {
                        let plan = search::plan_cancellable(&db, q, &opt, limit, &cancel)?;
                        if rg {
                            search::stream_lines(
                                &db,
                                &plan,
                                cancel,
                                limits,
                                if flags.quiet {
                                    search::BodyOrder::Completion
                                } else {
                                    search::BodyOrder::Sorted
                                },
                                &mut |path, attr| {
                                    paths.as_mut().is_none_or(|paths| paths.accepts(path, attr))
                                },
                                |id, lines| indexed_hit(id, Some(lines)),
                            )?
                        } else {
                            search::stream(&db, &plan, cancel, |id| indexed_hit(id, None))?.3
                        }
                    };
                    stats.skipped += skipped_files;
                    stats.read_error |= skipped_files > 0;
                    (stats, skipped_dirs)
                };
            if json && !flags.quiet {
                w.write_all(if matched { b"]\n" } else { b"[]\n" })?
            }
            w.flush()?;
            // rg distinguishes an implicit walk that found no searchable files
            // from an explicit path (including ".") that yielded no matches.
            let no_files = rg
                && cmd == "--content"
                && opt.folder_implicit
                && limit != Some(0)
                && !stats.searched;
            if diagnostics {
                let engine = if direct { "filesystem" } else { stats.engine() };
                report_diagnostics(engine, first_match, started, stats, skipped_dirs);
            } else {
                let other = stats.skipped - stats.timed_out - stats.overlong;
                if stats.overlong > 0 {
                    eprintln!("Skipped {} files. {}", stats.overlong, content::LineTooLong);
                }
                if other > 0 {
                    eprintln!("Skipped {other} unreadable or unsupported files");
                }
                if stats.timed_out > 0 {
                    eprintln!("Skipped {} files after parser timeout", stats.timed_out);
                }
                if skipped_dirs > 0 {
                    eprintln!("Skipped {skipped_dirs} unreadable directories");
                }
                if no_files && skipped_dirs == 0 {
                    eprintln!("No files were searched. Check the current folder and file filters.");
                }
            }
            let failed = input_error
                || stats.read_error
                || stats.timed_out > 0
                || stats.overlong > 0
                || skipped_dirs > 0;
            if no_files || (failed && !(flags.quiet && matched)) {
                return Ok(2);
            }
            return Ok(i32::from(!matched));
        }
        _ => bail!("Unknown option. {HELP}"),
    }
    Ok(0)
}

fn report_diagnostics(
    engine: &str,
    first_match: Option<f64>,
    started: std::time::Instant,
    stats: search::SearchStats,
    skipped_dirs: u64,
) {
    eprintln!(
        "{}",
        serde_json::json!({
            "search_engine": engine,
            "first_match_ms": first_match,
            "elapsed_ms": started.elapsed().as_secs_f64() * 1000.0,
            "skipped_files": stats.skipped,
            "timed_out_files": stats.timed_out,
            "overlong_files": stats.overlong,
            "skipped_directories": skipped_dirs,
        })
    );
}

fn redirected_stdin() -> bool {
    // NUL is a character device. Many launchers inherit it without piping any input.
    matches!(
        unsafe { GetFileType(GetStdHandle(STD_INPUT_HANDLE)) },
        FILE_TYPE_PIPE | FILE_TYPE_DISK
    )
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
    limits: content::LineLimits,
) -> io::Result<()> {
    if color {
        writeln!(out, "\x1b[96m{}\x1b[0m", path.display())?;
    } else {
        writeln!(out, "{}", path.display())?;
    }
    let mut previous = None;
    for line in &lines.lines {
        if (limits.before > 0 || limits.after > 0)
            && previous.is_some_and(|n| line.line_number > n + 1)
        {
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
        if limits.only_matching && !limits.invert {
            let label = match_location(line);
            if color {
                writeln!(out, "\x1b[32m{label}\x1b[0m:\x1b[1;31m{}\x1b[0m", line.text)?;
            } else {
                writeln!(out, "{label}:{}", line.text)?;
            }
            continue;
        }
        let Some(matcher) = matcher.filter(|_| !limits.invert) else {
            let suffix = if line.truncated { "…" } else { "" };
            writeln!(out, "{}:{}{suffix}", match_location(line), line.text)?;
            continue;
        };
        // Re-running anchors or word assertions on a clipped preview would
        // treat the artificial edges as real line boundaries.
        let mut ranges = if line.truncated {
            line.location
                .as_ref()
                .map(|m| {
                    m.match_start.saturating_sub(m.preview_start)
                        ..m.match_end
                            .saturating_sub(m.preview_start)
                            .min(line.text.len())
                })
                .into_iter()
                .collect()
        } else {
            matcher.match_ranges(&line.text)
        };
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
        if start > 0 || line.omitted_start() {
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
        } else if line.omitted_end {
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
        if ext
            .to_str()
            .is_none_or(|ext| content::run_worker(ext).is_err())
        {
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
    let e = match run(args) {
        Ok(0) => return,
        Ok(code) => std::process::exit(code),
        Err(error) => error,
    };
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
    std::process::exit(if gui { 1 } else { 2 });
}

#[cfg(test)]
mod invariants;
