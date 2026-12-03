use crate::{
    config::{Config, DEVELOPMENT_FOLDERS},
    index,
    search::{self, FileFilter, Options},
};
use anyhow::{Result, ensure};
use memchr::memmem::Finder;
use rusqlite::{Connection, types::ValueRef};
use std::{
    cmp::Ordering,
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{AcqRel, Acquire, Relaxed, Release},
        },
    },
};

pub(crate) struct Cache {
    pub path: PathBuf,
    stopped: AtomicBool,
    loading: AtomicBool,
    requested: AtomicBool,
    published: AtomicU64,
    state: Mutex<Option<Revision>>,
}

// SQLite data_version is comparable only on the same connection. Keep this
// observer in autocommit and bracket the first read of each worker snapshot.
struct Revision {
    observer: Connection,
    attempted: Option<i64>,
    loaded: Option<(i64, Arc<Names>)>,
}

impl Cache {
    pub fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            stopped: AtomicBool::new(false),
            loading: AtomicBool::new(false),
            requested: AtomicBool::new(false),
            published: AtomicU64::new(0),
            state: Mutex::new(None),
        })
    }

    pub fn stop(&self) {
        self.stopped.store(true, Relaxed);
    }

    pub fn publication(&self) -> u64 {
        self.published.load(Acquire)
    }

    pub fn warm(self: &Arc<Self>, config: Config, report: fn(&Arc<Self>, u64)) {
        self.requested.store(true, Release);
        if self.stopped.load(Relaxed) || self.loading.swap(true, AcqRel) {
            return;
        }
        let cache = self.clone();
        std::thread::spawn(move || {
            let _cleanup = index::ReaderCleanup(&config);
            loop {
                cache.requested.store(false, Release);
                let _ = cache.load(&config, report);
                cache.loading.store(false, Release);
                if cache.stopped.load(Relaxed)
                    || !cache.requested.load(Acquire)
                    || cache.loading.swap(true, AcqRel)
                {
                    break;
                }
            }
        });
    }

    fn load(self: &Arc<Self>, config: &Config, report: impl FnOnce(&Arc<Self>, u64)) -> Result<()> {
        if self.state.lock().unwrap().is_none() {
            let observer = index::reader_at(config, &self.path)?;
            *self.state.lock().unwrap() = Some(Revision {
                observer,
                attempted: None,
                loaded: None,
            });
        }
        let db = index::reader_at(config, &self.path)?;
        let version = {
            let mut state = self.state.lock().unwrap();
            let state = state.as_mut().unwrap();
            let now = data_version(&state.observer)?;
            if self.stopped.load(Relaxed) || state.attempted == Some(now) {
                return Ok(());
            }
            pin_snapshot(&db)?;
            if data_version(&state.observer)? != now {
                self.requested.store(true, Release);
                return Ok(());
            }
            state.attempted = Some(now);
            state.loaded = None;
            now
        };
        db.progress_handler(
            4096,
            Some({
                let cache = self.clone();
                move || cache.stopped.load(Relaxed)
            }),
        );
        let count: u64 = db.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
        report(self, count);
        match Names::load(&db, count as usize, &self.stopped, memory_budget(config)) {
            Ok(names) if !self.stopped.load(Relaxed) => {
                let mut state = self.state.lock().unwrap();
                let state = state.as_mut().unwrap();
                if data_version(&state.observer)? == version {
                    state.loaded = Some((version, Arc::new(names)));
                    self.published.fetch_add(1, Release);
                }
            }
            Err(_) if !self.stopped.load(Relaxed) => {
                drop(db);
                let _ = index::prefetch(&self.path, &self.stopped);
            }
            _ => {}
        }
        Ok(())
    }

    pub fn begin(&self, db: &Connection) -> Result<Option<Arc<Names>>> {
        let state = self.state.lock().unwrap();
        if !self.stopped.load(Relaxed)
            && let Some(state) = state.as_ref()
            && let Some((version, names)) = &state.loaded
            && data_version(&state.observer).ok() == Some(*version)
        {
            pin_snapshot(db)?;
            return Ok(
                (data_version(&state.observer).ok() == Some(*version)).then(|| names.clone())
            );
        }
        db.execute_batch("BEGIN")?;
        Ok(None)
    }
}

fn data_version(db: &Connection) -> rusqlite::Result<i64> {
    db.pragma_query_value(None, "data_version", |row| row.get(0))
}

fn pin_snapshot(db: &Connection) -> Result<()> {
    db.execute_batch("BEGIN")?;
    db.query_row("SELECT EXISTS (SELECT 1 FROM meta)", [], |_| Ok(()))?;
    Ok(())
}

fn memory_budget(config: &Config) -> usize {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetPerformanceInfo, PERFORMANCE_INFORMATION,
    };
    let mut info = PERFORMANCE_INFORMATION::default();
    let size = std::mem::size_of_val(&info) as u32;
    let cap = if config.mode == "low" { 128 } else { 768 } * 1024 * 1024;
    if unsafe { K32GetPerformanceInfo(&mut info, size) } == 0 {
        return cap.min(128 * 1024 * 1024);
    }
    cap.min(info.PhysicalAvailable.saturating_mul(info.PageSize) / 8)
}

struct Entry {
    id: i64,
    size: i64,
    modified: i64,
    end: u32,
    directory: u32,
    attributes: u32,
    different_path_name: bool,
    has_size: bool,
    has_modified: bool,
}

struct Directory {
    prefix: String,
    excluded: bool,
}

pub(crate) struct Names {
    entries: Vec<Entry>,
    names: Vec<u8>,
    directories: Vec<Directory>,
    path_names: HashMap<i64, String>,
    stored_attributes: bool,
}

impl Names {
    fn load(db: &Connection, count: usize, cancel: &AtomicBool, budget: usize) -> Result<Self> {
        ensure!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))?
                == index::VERSION,
            "Search cache requires the current index format"
        );
        let entry_bytes = count.saturating_mul(std::mem::size_of::<Entry>());
        ensure!(entry_bytes < budget, "Search cache exceeds memory budget");
        let mut directories = vec![Directory {
            prefix: String::new(),
            excluded: false,
        }];
        let mut slots = HashMap::from([(0, 0)]);
        let mut directory_bytes = 0usize;
        let mut dirs = db.prepare(
            "WITH RECURSIVE dirs(id,path) AS (
                 SELECT 0,''
                 UNION ALL
                 SELECT f.id, CASE WHEN f.parent=0 THEN lower(f.name)
                                   ELSE rtrim(d.path, '\\') || '\\' || lower(f.name) END
                 FROM dirs d JOIN files f ON f.parent=d.id WHERE (f.attr&16)!=0
             )
             SELECT id, path FROM dirs WHERE id!=0",
        )?;
        let mut rows = dirs.query([])?;
        while let Some(row) = rows.next()? {
            ensure!(!cancel.load(Relaxed), "Cancelled");
            let id: i64 = row.get(0)?;
            let path = row.get_ref(1)?.as_str()?;
            let mut prefix = path.trim_end_matches('\\').to_owned();
            prefix.push('\\');
            directory_bytes += prefix.capacity() + std::mem::size_of::<Directory>() * 2 + 48;
            ensure!(
                directory_bytes < budget - entry_bytes,
                "Search cache exceeds memory budget"
            );
            slots.insert(id, u32::try_from(directories.len())?);
            directories.push(Directory {
                prefix,
                excluded: dev_path(path),
            });
        }
        drop(rows);
        drop(dirs);

        let mut cache = Self {
            entries: Vec::new(),
            names: Vec::new(),
            directories,
            path_names: HashMap::new(),
            stored_attributes: index::has_stored_attributes(db)?,
        };
        cache.entries.try_reserve_exact(count)?;
        let name_budget = (budget - entry_bytes - directory_bytes).min(u32::MAX as usize);
        cache
            .names
            .try_reserve_exact(count.saturating_mul(18).min(name_budget))?;
        let mut stmt =
            db.prepare("SELECT id,parent,attr,raw,display,norm,size,mtime FROM files ORDER BY id")?;
        let mut rows = stmt.query([])?;
        let mut alternate_bytes = 0usize;
        while let Some(row) = rows.next()? {
            if cache.entries.len() % 4096 == 0 {
                ensure!(!cancel.load(Relaxed), "Cancelled");
            }
            let name = match row.get_ref(4)? {
                ValueRef::Text(display) => display,
                _ => row.get_ref(3)?.as_blob()?,
            };
            let normalized = match row.get_ref(5)? {
                ValueRef::Text(folded) => Some(folded),
                _ => None,
            };
            let start = cache.names.len();
            let folded = normalized.unwrap_or(name);
            let end = start + folded.len();
            if end > cache.names.capacity() {
                let capacity = (cache.names.capacity()
                    + (cache.names.capacity() / 4).max(1024 * 1024))
                .max(end)
                .min(name_budget.saturating_sub(alternate_bytes));
                ensure!(capacity >= end, "Search cache exceeds memory budget");
                cache
                    .names
                    .try_reserve_exact(capacity - cache.names.len())?;
            }
            cache.names.extend_from_slice(folded);
            if normalized.is_none() {
                cache.names[start..end].make_ascii_lowercase();
            }
            let id = row.get(0)?;
            // Name sort uses Unicode folding. SQLite's path collation only folds ASCII.
            if normalized.is_some() {
                let mut path_name = std::str::from_utf8(name)?.to_owned();
                path_name.make_ascii_lowercase();
                alternate_bytes += path_name.capacity() + 72;
                ensure!(
                    alternate_bytes <= name_budget - cache.names.capacity(),
                    "Search cache exceeds memory budget"
                );
                cache.path_names.insert(id, path_name);
            }
            let parent: i64 = row.get(1)?;
            let directory = *slots
                .get(&parent)
                .ok_or_else(|| anyhow::anyhow!("Missing parent"))?;
            let size: Option<i64> = row.get(6)?;
            let modified: Option<i64> = row.get(7)?;
            cache.entries.push(Entry {
                id,
                size: size.unwrap_or_default(),
                modified: modified.unwrap_or_default(),
                end: end as u32,
                directory,
                attributes: row.get(2)?,
                different_path_name: normalized.is_some(),
                has_size: size.is_some(),
                has_modified: modified.is_some(),
            });
        }
        Ok(cache)
    }

    pub fn supports(query: &str, options: &Options) -> bool {
        !options.case
            && !options.word
            && !options.path
            && !options.regex
            && options.content.is_none()
            && options.folder.is_none()
            && matches!(
                options.sort.as_str(),
                "" | "name" | "path" | "size" | "date"
            )
            && options
                .files
                .iter()
                .all(|f| matches!(f, FileFilter::Files | FileFilter::Folders))
            && query.len() <= 16384
    }

    // A simple literal query uses the same tokenization and fold as the SQL
    // planner. Operators and advanced options continue through that planner.
    pub fn terms(query: &str, options: &Options) -> Option<Vec<String>> {
        if !Self::supports(query, options) {
            return None;
        }
        let terms = search::words(query).ok()?;
        (terms.len() <= 128
            && terms.iter().all(|term| {
                !term.contains([':', '*', '?', '\0'])
                    && !term.starts_with('!')
                    && term != "|"
                    && !["and", "or", "not"]
                        .iter()
                        .any(|word| term.eq_ignore_ascii_case(word))
            }))
        .then(|| terms.into_iter().map(|term| term.to_lowercase()).collect())
    }

    pub fn stream(
        &self,
        terms: &[String],
        options: &Options,
        cancel: &AtomicBool,
        first_batch: usize,
        mut emit: impl FnMut(i64) -> Result<()>,
    ) -> Result<bool> {
        if options.exclude_hidden && !self.stored_attributes {
            return Ok(false);
        }
        let finders: Vec<_> = terms
            .iter()
            .map(|term| Finder::new(term.as_bytes()))
            .collect();
        let folders = options.files.is_empty()
            || options
                .files
                .iter()
                .any(|f| matches!(f, FileFilter::Folders));
        let files = options.files.is_empty()
            || options.files.iter().any(|f| matches!(f, FileFilter::Files));
        let mut matches = Vec::new();
        let mut offset = 0;
        for (i, entry) in self.entries.iter().enumerate() {
            if i % 4096 == 0 {
                ensure!(!cancel.load(Relaxed), "Cancelled");
            }
            let end = entry.end as usize;
            let name = &self.names[offset..end];
            offset = end;
            let folder = entry.attributes & 16 != 0;
            if ((folder && !folders) || (!folder && !files))
                || (options.exclude_hidden && entry.attributes & 2 != 0)
                || !finders.iter().all(|finder| finder.find(name).is_some())
            {
                continue;
            }
            if options.exclude_dev
                && (self.directories[entry.directory as usize].excluded
                    || (folder && dev_path(std::str::from_utf8(name)?)))
            {
                continue;
            }
            matches.push(i as u32);
        }
        ensure!(!cancel.load(Relaxed), "Cancelled");
        let compare = |a: &u32, b: &u32| {
            let (a, b) = (*a as usize, *b as usize);
            let left = &self.entries[a];
            let right = &self.entries[b];
            let order = match options.sort.as_str() {
                "path" => self.compare_path(a, b),
                "size" => left
                    .has_size
                    .then_some(left.size)
                    .cmp(&right.has_size.then_some(right.size)),
                "date" => left
                    .has_modified
                    .then_some(left.modified)
                    .cmp(&right.has_modified.then_some(right.modified)),
                _ => self.name(a).cmp(self.name(b)),
            };
            let order = order.then(a.cmp(&b)); // Entries are in ID order.
            if options.desc { order.reverse() } else { order }
        };
        let first_batch = first_batch.min(matches.len());
        if first_batch < matches.len() {
            matches.select_nth_unstable_by(first_batch, compare);
        }
        let (first, rest) = matches.split_at_mut(first_batch);
        for batch in [first, rest] {
            ensure!(!cancel.load(Relaxed), "Cancelled");
            batch.sort_unstable_by(compare);
            for &i in batch.iter() {
                ensure!(!cancel.load(Relaxed), "Cancelled");
                emit(self.entries[i as usize].id)?;
            }
        }
        Ok(true)
    }

    fn name(&self, i: usize) -> &[u8] {
        let start = if i == 0 {
            0
        } else {
            self.entries[i - 1].end as usize
        };
        &self.names[start..self.entries[i].end as usize]
    }

    fn path_name(&self, i: usize) -> &[u8] {
        let entry = &self.entries[i];
        if entry.different_path_name {
            self.path_names[&entry.id].as_bytes()
        } else {
            self.name(i)
        }
    }

    fn compare_path(&self, a: usize, b: usize) -> Ordering {
        let left = self.entries[a].directory;
        let right = self.entries[b].directory;
        let an = self.path_name(a);
        let bn = self.path_name(b);
        if left == right {
            return an.cmp(bn);
        }
        let ap = self.directories[left as usize].prefix.as_bytes();
        let bp = self.directories[right as usize].prefix.as_bytes();
        let common = ap.len().min(bp.len());
        ap[..common].cmp(&bp[..common]).then_with(|| {
            ap[common..]
                .iter()
                .chain(an)
                .cmp(bp[common..].iter().chain(bn))
        })
    }
}

fn dev_path(path: &str) -> bool {
    path.split(['\\', '/'])
        .any(|part| DEVELOPMENT_FOLDERS.contains(&part))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn add(db: &Connection, parent: i64, name: &str, attr: u32) -> i64 {
        index::put(db, parent, OsStr::new(name), attr, None, None, None).unwrap()
    }

    #[test]
    fn cached_search_matches_sql_filters_and_order() {
        let db = Connection::open_in_memory().unwrap();
        index::schema(&db).unwrap();
        index::finish(&db, true).unwrap();
        let root = add(&db, 0, r"C:\", 16);
        let nested = add(&db, root, "DOC", 16);
        let dev = add(&db, nested, "node_modules", 16);
        let dev_child = add(&db, dev, "lib", 16);
        let nested_root = add(&db, 0, r"C:\DOC", 16);
        add(&db, root, "doc-old.txt", 0);
        let a = add(&db, nested, "Report A.txt", 0);
        let b = add(&db, nested_root, "report a.TXT", 0);
        db.execute("UPDATE files SET size=10,mtime=20 WHERE id=?", [a])
            .unwrap();
        db.execute("UPDATE files SET size=0,mtime=-1 WHERE id=?", [b])
            .unwrap();
        add(&db, dev_child, "report a.txt", 0);
        add(&db, nested, "숨김_report.txt", 2);
        add(&db, root, "Équipe-report.txt", 0);
        add(&db, root, "Êquipe-report.txt", 0);
        add(&db, root, "équipe-report.txt", 0);
        let count = db
            .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
            .unwrap();
        let cache = Names::load(&db, count, &Default::default(), 32 * 1024 * 1024).unwrap();
        for query in [
            "",
            "report",
            "REPORT txt",
            "\"report a\"",
            "équipe",
            "숨김",
            "missing",
        ] {
            for (sort, desc) in [
                ("name", false),
                ("name", true),
                ("path", false),
                ("path", true),
                ("size", false),
                ("size", true),
                ("date", false),
                ("date", true),
            ] {
                for opt in [
                    Options::default(),
                    Options {
                        files: vec![FileFilter::Files],
                        exclude_dev: true,
                        exclude_hidden: true,
                        ..Default::default()
                    },
                ] {
                    let opt = Options {
                        sort: sort.into(),
                        desc,
                        ..opt
                    };
                    let plan = search::plan(&db, query, &opt, None).unwrap();
                    let mut sql = Vec::new();
                    search::stream(&db, &plan, Default::default(), |id| {
                        sql.push(id);
                        Ok(())
                    })
                    .unwrap();
                    let terms = Names::terms(query, &opt).unwrap();
                    let mut actual = Vec::new();
                    assert!(
                        cache
                            .stream(&terms, &opt, &Default::default(), 2, |id| {
                                actual.push(id);
                                Ok(())
                            })
                            .unwrap()
                    );
                    assert_eq!(actual, sql, "{query:?} sorted by {sort}, desc={desc}");
                }
            }
        }
    }

    #[test]
    fn commits_refresh_the_indexed_count_and_invalidate_cached_names() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        let writer = Connection::open(&path).unwrap();
        index::schema(&writer).unwrap();
        index::finish(&writer, false).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        let root = add(&writer, 0, r"C:\", 16);
        let config = Config::default();
        let cache = Cache::new(path.clone());
        cache
            .load(&config, |_, count| assert_eq!(count, 1))
            .unwrap();
        assert_eq!(cache.publication(), 1);
        let old = index::reader_at(&config, &path).unwrap();
        let old_names = cache.begin(&old).unwrap().unwrap();
        let added = add(&writer, root, "new-file.txt", 0);
        let fresh = index::reader_at(&config, &path).unwrap();
        assert!(cache.begin(&fresh).unwrap().is_none());
        cache
            .load(&config, |_, count| assert_eq!(count, 2))
            .unwrap();
        assert_eq!(cache.publication(), 2);
        let reader = index::reader_at(&config, &path).unwrap();
        let new_names = cache.begin(&reader).unwrap().unwrap();
        assert_eq!(old_names.entries.len(), 1);
        assert_eq!(new_names.entries[1].id, added);
    }
}
