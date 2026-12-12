use crate::{config::Config, content, index, search};
use anyhow::{Context, Result, ensure};
use ignore::{IncrementalIgnore, WalkBuilder, WalkState, overrides::OverrideBuilder};
use rusqlite::Connection;
use std::{
    fs,
    io::{self, Write},
    os::windows::fs::MetadataExt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    thread,
    time::Instant,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
};

pub(crate) fn resolve_inputs(inputs: Vec<PathBuf>) -> Result<(Vec<PathBuf>, bool)> {
    let mut roots = Vec::<PathBuf>::new();
    let mut failed = false;
    for input in inputs {
        ensure!(!input.as_os_str().is_empty(), "Expected a search path");
        let path = std::path::absolute(input)?;
        if roots
            .iter()
            .any(|other| index::same_directory(other, &path))
        {
            continue;
        }
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(error) => {
                eprintln!("Open {}: {error}", path.display());
                failed = true;
                continue;
            }
        };
        ensure!(
            meta.is_dir() || meta.is_file(),
            "Expected a file or directory: {}",
            path.display()
        );
        roots.push(path);
    }
    Ok((roots, failed))
}

/// Inspect regex literals, including class ranges and escapes, so syntax such
/// as a named capture or a Unicode property does not force case sensitivity.
pub(crate) fn smart_case(pattern: &str, fixed: bool) -> Result<bool> {
    use regex_syntax::ast::{self, Ast, ClassSetItem, Visitor};
    if fixed {
        return Ok(pattern.chars().any(char::is_uppercase));
    }
    ensure!(pattern.len() <= 16384, "Content search pattern too long");
    #[derive(Default)]
    struct Literals {
        any: bool,
        uppercase: bool,
    }
    impl Literals {
        fn add(&mut self, ch: char) {
            self.any = true;
            self.uppercase |= ch.is_uppercase();
        }
    }
    impl Visitor for Literals {
        type Output = bool;
        type Err = anyhow::Error;

        fn finish(self) -> Result<bool> {
            Ok(!self.any || self.uppercase)
        }
        fn visit_pre(&mut self, node: &Ast) -> Result<()> {
            if let Ast::Literal(literal) = node {
                self.add(literal.c);
            }
            Ok(())
        }
        fn visit_class_set_item_pre(&mut self, item: &ClassSetItem) -> Result<()> {
            match item {
                ClassSetItem::Literal(literal) => self.add(literal.c),
                ClassSetItem::Range(range) => {
                    self.add(range.start.c);
                    self.add(range.end.c);
                }
                _ => {}
            }
            Ok(())
        }
    }
    ast::visit(
        &ast::parse::Parser::new().parse(pattern)?,
        Literals::default(),
    )
}

#[derive(Default)]
pub(crate) struct Flags {
    pub globs: Vec<String>,
    pub no_ignore: bool,
    pub hidden: bool,
    pub context: Option<usize>,
    pub before: Option<usize>,
    pub after: Option<usize>,
    pub invert: bool,
    pub only_matching: bool,
    pub quiet: bool,
    pub output: Output,
}

#[derive(Default, Copy, Clone, PartialEq, Eq)]
pub(crate) enum Output {
    #[default]
    Lines,
    Paths,
    Count,
}

pub(crate) fn search_stdin(
    filter: &content::Filter,
    flags: &Flags,
    limit: Option<u64>,
    json: bool,
    diagnostics: bool,
) -> Result<i32> {
    // Emit JSON incrementally, including when a pipe stays open indefinitely.
    const HEADER: &[u8] = br#"[{"id":0,"name":"<stdin>","path":"<stdin>","directory":false,"size":null,"modified":null"#;
    let started = Instant::now();
    let mut first_match = None;
    let mut out = io::BufWriter::new(io::stdout().lock());
    let limits = flags.limits();
    let mut previous = None;
    let mut emit = |lines: &[content::MatchLine]| -> Result<()> {
        if diagnostics && first_match.is_none() {
            first_match = Some(started.elapsed().as_secs_f64() * 1000.0);
        }
        for line in lines {
            if json {
                if previous.is_none() {
                    out.write_all(HEADER)?;
                    out.write_all(br#","matches":["#)?;
                } else {
                    out.write_all(b",")?;
                }
                serde_json::to_writer(&mut out, line)?;
            } else {
                if (limits.before > 0 || limits.after > 0)
                    && previous.is_some_and(|n| line.line_number > n + 1)
                {
                    writeln!(out, "--")?;
                }
                let prefix = if line.omitted_start() { "…" } else { "" };
                let suffix = if line.omitted_end { "…" } else { "" };
                writeln!(out, "{prefix}{}{suffix}", line.text)?;
            }
            previous = Some(line.line_number);
        }
        if !lines.is_empty() {
            out.flush()?;
        }
        Ok(())
    };
    let count = if limit == Some(0) {
        0
    } else {
        match filter.stream_lines(io::stdin().lock(), limits, &mut emit) {
            Ok(count) => count,
            Err(error) => {
                if json && !flags.quiet {
                    if previous.is_some() {
                        out.write_all(b"],\"matches_truncated\":true}]\n")?;
                    } else {
                        writeln!(out, "[]")?;
                    }
                }
                return Err(error.context("Search standard input"));
            }
        }
    };
    if !flags.quiet {
        if count == 0 {
            if json {
                writeln!(out, "[]")?;
            }
        } else if json {
            if flags.output == Output::Lines {
                out.write_all(b"],\"matches_truncated\":false}]\n")?;
            } else {
                out.write_all(HEADER)?;
                if flags.output == Output::Count {
                    write!(out, r#","match_count":{count}"#)?;
                }
                out.write_all(b"}]\n")?;
            }
        } else {
            match flags.output {
                Output::Paths => writeln!(out, "<stdin>")?,
                Output::Count => writeln!(out, "{count}")?,
                Output::Lines => {}
            }
        }
        out.flush()?;
    }
    if diagnostics {
        crate::report_diagnostics("stdin", first_match, started, Default::default(), 0);
    }
    Ok(i32::from(count == 0))
}

pub(crate) fn attached_option(token: &str) -> Option<(&str, &str)> {
    let (flag, value) = token.split_at_checked(2)?;
    (matches!(flag, "-C" | "-A" | "-B" | "-g") && !value.is_empty()).then_some((flag, value))
}

impl Flags {
    pub fn validate_stdin(&self, sort: &str) -> Result<()> {
        // File filters don't exclude stdin, but invalid options are still errors.
        if !self.globs.is_empty() {
            self.walker(Path::new("."))?;
        }
        if !sort.is_empty() && sort != "relevance" {
            search::order_by(sort, false)?;
        }
        Ok(())
    }

    pub fn set_value(&mut self, flag: &str, value: &str) -> Result<()> {
        let count = || {
            value
                .parse::<usize>()
                .with_context(|| format!("{flag} requires a nonnegative line count"))
        };
        match flag {
            "-A" | "--after-context" => self.after = Some(count()?),
            "-B" | "--before-context" => self.before = Some(count()?),
            "-C" | "--context" => self.context = Some(count()?),
            _ => {
                ensure!(!value.is_empty(), "-g requires a glob");
                self.globs.push(value.to_owned());
            }
        }
        Ok(())
    }

    pub fn active(&self) -> bool {
        !self.globs.is_empty()
            || self.no_ignore
            || self.hidden
            || self.context.is_some()
            || self.before.is_some()
            || self.after.is_some()
            || self.invert
            || self.only_matching
            || self.quiet
            || self.output != Output::Lines
    }

    pub fn limits(&self) -> content::LineLimits {
        if self.quiet {
            return content::LineLimits {
                invert: self.invert,
                ..content::LineLimits::FIRST_MATCH
            };
        }
        content::LineLimits {
            invert: self.invert,
            only_matching: self.only_matching,
            ..match self.output {
                Output::Paths => content::LineLimits::FIRST_MATCH,
                Output::Count => content::LineLimits {
                    count_only: true,
                    ..content::LineLimits::UNLIMITED
                },
                Output::Lines => content::LineLimits {
                    before: self.before.or(self.context).unwrap_or(0),
                    after: self.after.or(self.context).unwrap_or(0),
                    ..content::LineLimits::UNLIMITED
                },
            }
        }
    }

    fn walker(&self, folder: &Path) -> Result<WalkBuilder> {
        let mut overrides = OverrideBuilder::new(folder);
        for glob in &self.globs {
            overrides
                .add(glob)
                .with_context(|| format!("Invalid -g glob {glob:?}"))?;
        }
        let mut walker = WalkBuilder::new(folder);
        walker
            .standard_filters(!self.no_ignore)
            .hidden(!self.hidden)
            .require_git(true)
            .overrides(overrides.build()?);
        if !self.no_ignore {
            walker.add_custom_ignore_filename(".rgignore");
        }
        Ok(walker)
    }

    fn traversals(&self, inputs: &[PathBuf], config: &Config) -> Result<Vec<WalkBuilder>> {
        let scratch = index::scratch()?;
        let mut walkers: Vec<WalkBuilder> = Vec::new();
        for input in inputs {
            // Path globs are relative to each input. Without globs all roots
            // can share the same traversal and worker pool.
            if self.globs.is_empty()
                && let Some(walker) = walkers.first_mut()
            {
                walker.add(input);
            } else {
                walkers.push(self.walker(input)?);
            }
        }
        let nested = inputs
            .iter()
            .filter(|path| {
                inputs
                    .iter()
                    .any(|parent| parent != *path && index::scope_within(path, parent))
            })
            .cloned()
            .collect::<Vec<_>>();
        for walker in &mut walkers {
            let scratch = scratch.clone();
            let config = config.clone();
            let nested = nested.clone();
            walker.filter_entry(move |entry| {
                entry.depth() == 0
                    || (!index::scope_within(entry.path(), &scratch)
                        && !index::runtime_artifact(&config, entry.path())
                        && !nested
                            .iter()
                            .any(|root| index::same_directory(entry.path(), root))
                        && (entry.file_type().is_some_and(|ty| ty.is_file())
                            || entry.metadata().is_ok_and(|m| {
                                !m.is_dir()
                                    || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                            })))
            });
        }
        Ok(walkers)
    }
}

pub(crate) struct IndexPaths {
    matchers: Vec<IncrementalIgnore>,
    check_attributes: bool,
}

impl IndexPaths {
    /// Follow directory rows only. A rejected directory's children never enter
    /// the candidate set, even if millions of files are indexed below it.
    pub(crate) fn prepare(db: &Connection, inputs: &[PathBuf], flags: &Flags) -> Result<Self> {
        let mut roots = Vec::new();
        let mut matchers = Vec::new();
        // IncrementalIgnore would stat each path on Windows. Prefer stored
        // attributes, retaining the matcher's live check for older profiles.
        let check_attributes = !flags.hidden && index::has_stored_attributes(db)?;
        let build = |root: &Path| -> Result<_> {
            let mut walker = flags.walker(root)?;
            if check_attributes {
                walker.hidden(false);
            }
            Ok(walker.build_matchers())
        };
        if !inputs.is_empty() {
            for folder in inputs {
                let root = matchers.len();
                matchers.extend(build(folder)?);
                for (id, _) in index::scope_roots(db, folder)? {
                    roots.push((id, index::path(db, id)?, root));
                }
            }
        } else {
            let mut stmt = db.prepare(
                "SELECT f.id,n.raw FROM files f JOIN lookup_names n ON n.id=f.id
                WHERE f.parent=0 AND (f.attr&16)!=0",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let path = PathBuf::from(index::unpack(row.get_ref(1)?.as_blob()?)?);
                roots.push((row.get(0)?, path.clone(), matchers.len()));
                matchers.extend(build(&path)?);
            }
        }
        db.execute_batch("CREATE TEMP TABLE rg_dirs(id INTEGER PRIMARY KEY)")?;
        let mut put = db.prepare("INSERT OR IGNORE INTO temp.rg_dirs VALUES (?)")?;
        let mut children = db.prepare(
            "SELECT f.id,n.raw,f.attr FROM files f JOIN lookup_names n ON n.id=f.id
            WHERE f.parent=?1 AND (f.attr&16)!=0",
        )?;
        while let Some((id, path, root)) = roots.pop() {
            let matcher = &mut matchers[root];
            if put.execute([id])? == 0 {
                continue;
            }
            let mut rows = children.query([id])?;
            while let Some(row) = rows.next()? {
                let name = index::unpack(row.get_ref(1)?.as_blob()?)?;
                index::validate_component(&name)?;
                let child = path.join(name);
                if accepted(matcher, &child, true, check_attributes, row.get(2)?) {
                    roots.push((row.get(0)?, child, root));
                }
            }
        }
        matchers.sort_by_key(|matcher| std::cmp::Reverse(matcher.root().components().count()));
        Ok(Self {
            matchers,
            check_attributes,
        })
    }

    pub(crate) fn accepts(&mut self, path: &Path, attr: u32) -> bool {
        self.matchers
            .iter_mut()
            .find(|matcher| index::scope_within(path, matcher.root()))
            .is_some_and(|matcher| accepted(matcher, path, false, self.check_attributes, attr))
    }
}

fn accepted(
    matcher: &mut IncrementalIgnore,
    path: &Path,
    directory: bool,
    check_attributes: bool,
    attr: u32,
) -> bool {
    let matched = matcher.matched(relative(path, matcher.root()), directory);
    if !matched.is_none() {
        return matched.is_whitelist();
    }
    !check_attributes
        || (attr & FILE_ATTRIBUTE_HIDDEN == 0
            && !path
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b".")))
}

fn relative<'a>(path: &'a Path, root: &Path) -> &'a Path {
    let mut components = path.components();
    for _ in root.components() {
        components.next();
    }
    components.as_path()
}

pub(crate) fn stream(
    inputs: &[PathBuf],
    flags: &Flags,
    config: &Config,
    options: &search::Options,
    limit: Option<u64>,
    mut emit: impl FnMut(search::Hit, content::LineMatches) -> Result<()>,
) -> Result<(search::SearchStats, u64)> {
    let Some(search::ContentSearch::Preset(request)) = &options.content else {
        anyhow::bail!("rg search requires a content pattern");
    };
    let types = request.scope()?;
    let filter = request
        .filter(options.case, options.word, config.document_cache_mib())?
        .with_access(search::read_policy(options));
    let limits = flags.limits();
    let walkers = flags.traversals(inputs, config)?;
    if limit == Some(0) {
        return Ok((search::SearchStats::default(), 0));
    }
    // Traversal threads also own the content scanners, so slow output cannot
    // queue up a tree's worth of paths or matching text.
    let threads = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    let (send, receive) = crossbeam_channel::bounded(threads);
    let stopped = AtomicBool::new(false);
    let cancel = content::Cancellation::new(&stopped, &stopped);
    let searched = AtomicBool::new(false);
    let skipped = AtomicU64::new(0);
    let timed_out = AtomicU64::new(0);
    let overlong = AtomicU64::new(0);
    let read_error = AtomicBool::new(false);
    let walk_errors = AtomicU64::new(0);
    thread::scope(|scope| {
        let (stopped, filter, skipped, timed_out, walk_errors) =
            (&stopped, &filter, &skipped, &timed_out, &walk_errors);
        let types = &types;
        let searched = &searched;
        let read_error = &read_error;
        let overlong = &overlong;
        let walk = scope.spawn(move || {
            for mut walker in walkers {
                if stopped.load(Relaxed) {
                    break;
                }
                walker.threads(threads).build_parallel().run(|| {
                    let mut scanner = filter.scanner();
                    let send = &send;
                    Box::new(move |entry| {
                        if stopped.load(Relaxed) {
                            return WalkState::Quit;
                        }
                        let entry = match entry {
                            Ok(entry) => entry,
                            Err(_) => {
                                walk_errors.fetch_add(1, Relaxed);
                                return WalkState::Continue;
                            }
                        };
                        if !entry.file_type().is_some_and(|ty| ty.is_file())
                            || !types.accepts(entry.path())
                        {
                            return WalkState::Continue;
                        }
                        if !searched.load(Relaxed) {
                            searched.store(true, Relaxed);
                        }
                        let result = catch_unwind(AssertUnwindSafe(|| {
                            scanner.matching_lines(entry.path(), false, &cancel, limits, &[])
                        }))
                        .unwrap_or_else(|_| {
                            scanner = filter.scanner();
                            Err(anyhow::anyhow!("File parser failed unexpectedly"))
                        });
                        match result {
                            Ok(lines) if lines.count > 0 => {
                                let Ok(metadata) = entry.metadata() else {
                                    skipped.fetch_add(1, Relaxed);
                                    read_error.store(true, Relaxed);
                                    return WalkState::Continue;
                                };
                                let (_, size, modified, _) =
                                    index::file_metadata(config, &metadata);
                                if send.send((entry, size, modified, lines)).is_err() {
                                    return WalkState::Quit;
                                }
                            }
                            Ok(_) => {}
                            Err(error) if !stopped.load(Relaxed) => {
                                skipped.fetch_add(1, Relaxed);
                                if error.is::<std::io::Error>() {
                                    read_error.store(true, Relaxed);
                                }
                                if error.is::<content::LineTooLong>() {
                                    overlong.fetch_add(1, Relaxed);
                                }
                                timed_out.fetch_add(
                                    u64::from(error.is::<content::DocumentTimeout>()),
                                    Relaxed,
                                );
                            }
                            Err(_) => return WalkState::Quit,
                        }
                        WalkState::Continue
                    })
                });
            }
        });
        let result: Result<()> = (|| {
            for (sequence, (entry, size, modified, lines)) in receive.iter().enumerate() {
                let hit = search::Hit {
                    id: sequence as i64 + 1,
                    name: entry.file_name().to_string_lossy().into_owned(),
                    native: entry.path().as_os_str().to_owned(),
                    path: entry.into_path(),
                    directory: false,
                    size,
                    modified,
                };
                emit(hit, lines)?;
                if limit.is_some_and(|limit| sequence as u64 + 1 >= limit) {
                    break;
                }
            }
            Ok(())
        })();
        stopped.store(true, Relaxed);
        drop(receive);
        walk.join()
            .map_err(|_| anyhow::anyhow!("Filesystem search worker failed"))?;
        result
    })?;
    Ok((
        search::SearchStats {
            searched: searched.load(Relaxed),
            skipped: skipped.load(Relaxed),
            timed_out: timed_out.load(Relaxed),
            overlong: overlong.load(Relaxed),
            read_error: read_error.load(Relaxed),
            ..search::SearchStats::default()
        },
        walk_errors.load(Relaxed),
    ))
}

/// Explicit sorting and queries that use the index grammar need metadata for
/// the selected tree. Collect the filtered entries in a disposable database.
pub(crate) fn snapshot(
    inputs: &[PathBuf],
    flags: &Flags,
    config: &Config,
) -> Result<(Connection, u64, u64)> {
    let walkers = flags.traversals(inputs, config)?;
    let mut db = Connection::open("")?;
    index::schema(&db)?;
    let tx = db.transaction()?;
    let mut parents = Vec::new();
    let mut skipped = 0;
    let mut skipped_files = 0;
    for entry in walkers.into_iter().flat_map(|walker| walker.build()) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let depth = entry.depth();
        // Discard stale ancestors when a directory disappears during the walk.
        parents.truncate(depth);
        if depth > parents.len() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            if entry.file_type().is_some_and(|ty| ty.is_file()) {
                skipped_files += 1;
            } else {
                skipped += 1;
            }
            continue;
        };
        let (parent, name) = if depth > 0 {
            (parents[depth - 1], entry.file_name())
        } else if metadata.is_dir() {
            (0, entry.path().as_os_str())
        } else {
            // Keep the filename separate from the full path for --search and --sort name.
            let dir = entry.path().parent().context("Expected a file parent")?;
            let id = index::put(&tx, 0, dir.as_os_str(), 16, None, None, None)?;
            (id, entry.file_name())
        };
        let id = index::metadata_entry(&tx, config, parent, name, &metadata)?;
        if metadata.is_dir() {
            parents.push(id);
        }
    }
    index::finish(&tx, false)?;
    tx.commit()?;
    db.execute_batch("CREATE TEMP VIEW rg_dirs AS SELECT id FROM main.files WHERE (attr&16)!=0")?;
    Ok((db, skipped, skipped_files))
}
