use crate::{config::Config, index};
use anyhow::{Context, Result, ensure};
use ignore::{
    gitignore::{Gitignore, GitignoreBuilder},
    overrides::{Override, OverrideBuilder},
};
use rusqlite::Connection;
use std::{
    collections::HashMap,
    fs,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    rc::Rc,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT,
};

type Rules = Option<Rc<Rule>>;

struct Rule {
    directory: PathBuf,
    matcher: Gitignore,
    parent: Rules,
}

pub(crate) struct Paths {
    globs: Override,
    roots: Vec<PathBuf>,
    rules: HashMap<PathBuf, Rules>,
}

impl Paths {
    pub(crate) fn new(globs: &[String], folder: Option<&Path>) -> Result<Self> {
        let mut builder = OverrideBuilder::new("");
        for glob in globs {
            builder
                .add(glob)
                .with_context(|| format!("Invalid -g glob {glob:?}"))?;
        }
        Ok(Self {
            globs: builder.build()?,
            roots: folder.into_iter().map(Path::to_owned).collect(),
            rules: HashMap::new(),
        })
    }

    pub(crate) fn set_index_roots(&mut self, db: &Connection) -> Result<()> {
        let mut stmt = db.prepare("SELECT raw FROM lookup_names WHERE parent=0")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            self.roots
                .push(index::unpack(row.get_ref(0)?.as_blob()?)?.into());
        }
        self.roots
            .sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        Ok(())
    }

    fn rules(&mut self, dir: &Path) -> Rules {
        if let Some(rules) = self.rules.get(dir) {
            return rules.clone();
        }
        if self.rules.len() >= 4096 {
            self.rules.clear();
        }
        let mut missing = Vec::new();
        let mut inherited = None;
        for ancestor in dir.ancestors() {
            if let Some(rules) = self.rules.get(ancestor) {
                inherited = rules.clone();
                break;
            }
            missing.push(ancestor);
            if ancestor.join(".git").exists() {
                break;
            }
        }
        for directory in missing.into_iter().rev() {
            let file = directory.join(".gitignore");
            // Do not read ignore files through links or download cloud placeholders.
            let local_file = fs::symlink_metadata(&file).is_ok_and(|m| {
                m.is_file()
                    && m.file_attributes()
                        & (FILE_ATTRIBUTE_REPARSE_POINT
                            | FILE_ATTRIBUTE_OFFLINE
                            | FILE_ATTRIBUTE_RECALL_ON_OPEN
                            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
                        == 0
            });
            if local_file {
                let mut builder = GitignoreBuilder::new("");
                let _ = builder.add(&file);
                if let Ok(matcher) = builder.build()
                    && !matcher.is_empty()
                {
                    inherited = Some(Rc::new(Rule {
                        directory: directory.to_owned(),
                        matcher,
                        parent: inherited,
                    }));
                }
            }
            self.rules.insert(directory.to_owned(), inherited.clone());
        }
        inherited
    }

    // The parent must be accepted separately so a negation inside a pruned
    // directory cannot bring that directory's files back into the search.
    fn accepts_entry(&mut self, path: &Path, relative: &Path, directory: bool) -> bool {
        if path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
        {
            return false;
        }
        let glob = self.globs.matched(relative, directory);
        if !glob.is_none() {
            return glob.is_whitelist();
        }
        let mut rules = path.parent().and_then(|parent| self.rules(parent));
        while let Some(rule) = rules {
            let matched = rule.matcher.matched(
                path.strip_prefix(&rule.directory).unwrap_or(path),
                directory,
            );
            if !matched.is_none() {
                return matched.is_whitelist();
            }
            rules = rule.parent.clone();
        }
        true
    }

    fn relative<'a>(path: &'a Path, root: &Path) -> &'a Path {
        let mut components = path.components();
        for _ in root.components() {
            components.next();
        }
        components.as_path()
    }

    pub(crate) fn accepts_indexed(&mut self, path: &Path) -> bool {
        let Some(root) = self
            .roots
            .iter()
            .find(|root| index::scope_within(path, root))
            .cloned()
        else {
            return false;
        };
        for parent in path.ancestors().skip(1) {
            if parent.components().count() <= root.components().count() {
                break;
            }
            if !self.accepts_entry(parent, Self::relative(parent, &root), true) {
                return false;
            }
        }
        self.accepts_entry(path, Self::relative(path, &root), false)
    }
}

/// Collect live directory entries in a private, disposable database so the
/// filename query, sorting, and document search use the same code as the index.
pub(crate) fn walk(folder: &Path, paths: &mut Paths, config: &Config) -> Result<(Connection, u64)> {
    let metadata = fs::metadata(folder).with_context(|| format!("Open {}", folder.display()))?;
    ensure!(metadata.is_dir(), "{} is not a directory", folder.display());
    let mut db = Connection::open("")?;
    index::schema(&db)?;
    let tx = db.transaction()?;
    let root = index::metadata_entry(&tx, config, 0, folder.as_os_str(), &metadata)?;
    let mut stack = vec![(root, folder.to_owned(), index::Directory::open(folder)?)];
    let scratch = index::scratch()?;
    let mut skipped = 0;
    while let Some((parent, dir, entries)) = stack.last_mut() {
        let entry = match entries.next_entry() {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                stack.pop();
                continue;
            }
            Err(_) => {
                skipped += 1;
                stack.pop();
                continue;
            }
        };
        let path = dir.join(&entry.name);
        let is_dir = entry.attr & FILE_ATTRIBUTE_DIRECTORY != 0;
        if index::scope_within(&path, &scratch)
            || index::runtime_artifact(config, &path)
            || !paths.accepts_entry(&path, Paths::relative(&path, folder), is_dir)
        {
            continue;
        }
        if is_dir && entry.attr & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        let id = index::put_scanned_entry(&tx, config, *parent, &entry)?;
        if is_dir {
            match index::Directory::open(&path) {
                Ok(entries) => stack.push((id, path, entries)),
                Err(_) => skipped += 1,
            }
        }
    }
    index::finish(&tx, false)?;
    tx.commit()?;
    Ok((db, skipped))
}
