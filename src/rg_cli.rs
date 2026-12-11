use crate::{config::Config, content, index, search};
use anyhow::{Context, Result, ensure};
use ignore::{IncrementalIgnore, WalkBuilder, WalkState, overrides::OverrideBuilder};
use rusqlite::Connection;
use std::{
    fs,
    os::windows::fs::MetadataExt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    thread,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
};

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
    pub output: Output,
}

#[derive(Default, Copy, Clone, PartialEq, Eq)]
pub(crate) enum Output {
    #[default]
    Lines,
    Paths,
    Count,
}

pub(crate) fn attached_option(token: &str) -> Option<(&str, &str)> {
    let (flag, value) = token.split_at_checked(2)?;
    (matches!(flag, "-C" | "-A" | "-B" | "-g") && !value.is_empty()).then_some((flag, value))
}

impl Flags {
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
            || self.output != Output::Lines
    }

    pub fn limits(&self) -> content::LineLimits {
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

    fn traversal(&self, folder: &Path, config: &Config) -> Result<WalkBuilder> {
        ensure!(
            fs::metadata(folder)
                .with_context(|| format!("Open {}", folder.display()))?
                .is_dir(),
            "{} is not a directory",
            folder.display()
        );
        let scratch = index::scratch()?;
        let config = config.clone();
        let mut walker = self.walker(folder)?;
        walker.filter_entry(move |entry| {
            entry.depth() == 0
                || (!index::scope_within(entry.path(), &scratch)
                    && !index::runtime_artifact(&config, entry.path())
                    && entry.metadata().is_ok_and(|m| {
                        !m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                    }))
        });
        Ok(walker)
    }
}

pub(crate) struct IndexPaths {
    matchers: Vec<IncrementalIgnore>,
    check_attributes: bool,
}

impl IndexPaths {
    /// Follow directory rows only. A rejected directory's children never enter
    /// the candidate set, even if millions of files are indexed below it.
    pub(crate) fn prepare(db: &Connection, folder: Option<&Path>, flags: &Flags) -> Result<Self> {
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
        if let Some(folder) = folder {
            matchers.extend(build(folder)?);
            for (id, _) in index::scope_roots(db, folder)? {
                roots.push((id, index::path(db, id)?, 0));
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
    folder: &Path,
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
    let mut walker = flags.traversal(folder, config)?;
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
    let skipped = AtomicU64::new(0);
    let timed_out = AtomicU64::new(0);
    let walk_errors = AtomicU64::new(0);
    thread::scope(|scope| {
        let (stopped, filter, skipped, timed_out, walk_errors) =
            (&stopped, &filter, &skipped, &timed_out, &walk_errors);
        let types = &types;
        let walk = scope.spawn(move || {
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
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        scanner.matching_lines(entry.path(), false, &cancel, limits, &[])
                    }))
                    .unwrap_or_else(|_| {
                        scanner = filter.scanner();
                        Err(anyhow::anyhow!("File parser failed unexpectedly"))
                    });
                    match result {
                        Ok(lines) if lines.count > 0 => {
                            if send.send((entry, lines)).is_err() {
                                return WalkState::Quit;
                            }
                        }
                        Ok(_) => {}
                        Err(error) if !stopped.load(Relaxed) => {
                            skipped.fetch_add(1, Relaxed);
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
        });
        let result: Result<()> = (|| {
            for (sequence, (entry, lines)) in receive.iter().enumerate() {
                let (_, size, modified, _) = index::file_metadata(config, &entry.metadata()?);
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
            skipped: skipped.load(Relaxed),
            timed_out: timed_out.load(Relaxed),
            ..search::SearchStats::default()
        },
        walk_errors.load(Relaxed),
    ))
}

/// Explicit sorting and queries that use the index grammar need metadata for
/// the selected tree. Collect the filtered entries in a disposable database.
pub(crate) fn snapshot(folder: &Path, flags: &Flags, config: &Config) -> Result<(Connection, u64)> {
    let walker = flags.traversal(folder, config)?;
    let mut db = Connection::open("")?;
    index::schema(&db)?;
    let tx = db.transaction()?;
    let mut parents = Vec::new();
    let mut skipped = 0;
    for entry in walker.build() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let depth = entry.depth();
        let parent = if depth == 0 { 0 } else { parents[depth - 1] };
        let name = if depth == 0 {
            folder.as_os_str()
        } else {
            entry.file_name()
        };
        let id = index::metadata_entry(&tx, config, parent, name, &entry.metadata()?)?;
        if entry.file_type().is_some_and(|ty| ty.is_dir()) {
            parents.truncate(depth);
            parents.push(id);
        }
    }
    index::finish(&tx, false)?;
    tx.commit()?;
    Ok((db, skipped))
}
