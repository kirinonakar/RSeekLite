use crate::{
    config::{Config, DEVELOPMENT_FOLDERS},
    index,
    search::{self, FileTypes, Options},
};
use anyhow::{Result, ensure};
use bytemuck::{Pod, Zeroable};
use memchr::memmem::Finder;
use rusqlite::{Connection, types::ValueRef};
use std::{
    cmp::Ordering,
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{AcqRel, Acquire, Relaxed, Release},
        },
    },
};

mod file;
use file::Data;

pub(crate) struct Cache {
    pub path: PathBuf,
    stopped: AtomicBool,
    loading: AtomicBool,
    requested: AtomicBool,
    published: AtomicU64,
    state: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    base: Option<Base>,
    view: Option<View>,
    reported: Option<i64>,
}

const MAX_OVERLAY: usize = 16_384;

struct Overlay {
    ids: Vec<i64>,
    shadowed: Vec<usize>,
    names: Names,
}

#[derive(Clone)]
pub(crate) struct View {
    base: Arc<Names>,
    overlay: Option<Arc<Overlay>>,
    pub revision: i64,
}

impl View {
    fn count(&self) -> u64 {
        let mut count = self.base.entries.len();
        if let Some(overlay) = &self.overlay {
            count = count - overlay.shadowed.len() + overlay.names.entries.len();
        }
        count as u64
    }

    fn with_changes(
        base: &Base,
        db: &Connection,
        revision: i64,
        previous: Option<&Self>,
    ) -> Result<Option<Self>> {
        let overlay = if base.revision == revision {
            None
        } else {
            let previous = previous
                .filter(|view| view.revision <= revision && Arc::ptr_eq(&view.base, &base.names));
            let since = previous.map_or(base.revision, |view| view.revision);
            let Some(updates) = changed_ids(db, since, revision)? else {
                return Ok(None);
            };
            let previous = previous.and_then(|view| view.overlay.as_deref());
            let mut ids = updates.clone();
            if let Some(previous) = previous {
                ids.extend_from_slice(&previous.ids);
                ids.sort_unstable();
                ids.dedup();
            }
            if ids.len() > MAX_OVERLAY || revision - base.revision > index::SEARCH_CHANGE_WINDOW {
                return Ok(None);
            }
            let shadowed = ids
                .iter()
                .filter_map(|&id| base.names.position(id))
                .collect();
            Some(Arc::new(Overlay {
                names: Names::load_changes(
                    db,
                    &ids,
                    previous,
                    &updates,
                    base.names.stored_attributes,
                )?,
                ids,
                shadowed,
            }))
        };
        Ok(Some(Self {
            base: base.names.clone(),
            overlay,
            revision,
        }))
    }

    fn find(&self, id: i64) -> Option<(&Names, usize)> {
        if let Some(overlay) = &self.overlay
            && overlay.ids.binary_search(&id).is_ok()
        {
            return overlay.names.position(id).map(|i| (&overlay.names, i));
        }
        self.base.position(id).map(|i| (self.base.as_ref(), i))
    }

    pub fn affects_results(
        &self,
        old: &Self,
        db: &Connection,
        query: &Query,
        options: &Options,
    ) -> Result<bool> {
        if self.revision == old.revision {
            return Ok(false);
        }
        if options.exclude_hidden && !self.base.stored_attributes {
            return Ok(true);
        }
        let Some(ids) = changed_ids(db, old.revision, self.revision)? else {
            return Ok(true);
        };
        let filter = Predicate::new(query, options);
        Ok(ids.into_iter().any(|id| {
            [old.find(id), self.find(id)]
                .into_iter()
                .flatten()
                .any(|(names, i)| {
                    let entry = &names.entries[i];
                    let types = &query.types;
                    let allowed = if entry.attributes & 16 != 0 {
                        types.folders
                    } else {
                        types.files
                            || names.extensions.name(entry.extension()).is_some_and(|ext| {
                                types.extensions.iter().any(|selected| selected == ext)
                            })
                    };
                    allowed && filter.matches(names, i)
                })
        }))
    }

    pub fn stream(
        &self,
        query: &Query,
        options: &Options,
        cancel: &AtomicBool,
        first_batch: usize,
        limit: Option<u64>,
        mut emit: impl FnMut(i64) -> Result<()>,
    ) -> Result<bool> {
        if options.exclude_hidden && !self.base.stored_attributes {
            return Ok(false);
        }
        if limit == Some(0) {
            return Ok(true);
        }
        let mut remaining = limit.unwrap_or(u64::MAX);
        let mut send = |id| {
            emit(id)?;
            remaining -= 1;
            Ok::<_, anyhow::Error>(remaining > 0)
        };
        let filter = Predicate::new(query, options);
        let shadowed = self
            .overlay
            .as_ref()
            .map_or(&[][..], |overlay| overlay.shadowed.as_slice());
        let delta = if let Some(overlay) = &self.overlay {
            filter.collect(&overlay.names, &[], cancel)?
        } else {
            Vec::new()
        };
        if query.words.is_empty()
            && options.sort == "path"
            && let Some(order) = self.base.path_order.get()
        {
            let types = SelectedTypes::new(&query.types, &self.base.extensions);
            let mut excluded = Vec::new();
            if !shadowed.is_empty() {
                excluded.resize(self.base.entries.len(), false);
                for &i in shadowed {
                    excluded[i] = true;
                }
            }
            // With only filters selected, the stored order can emit matches
            // immediately without a full scan before the first page.
            self.stream_ordered(
                if types.empty() { &[] } else { order },
                delta,
                options,
                cancel,
                |i| {
                    excluded.get(i).copied() != Some(true)
                        && types.matches(&self.base.entries[i])
                        && filter.matches(&self.base, i)
                },
                send,
            )?;
            return Ok(true);
        }
        let base = filter.collect(&self.base, shadowed, cancel)?;
        if options.sort == "path"
            && base.len() > 16_384
            && let Some(order) = self.base.path_order.get()
        {
            let mut matched = vec![false; self.base.entries.len()];
            for index in base {
                matched[index as usize] = true;
            }
            self.stream_ordered(order, delta, options, cancel, |i| matched[i], send)?;
            return Ok(true);
        }

        let overlay = self
            .overlay
            .as_ref()
            .map_or(self.base.as_ref(), |overlay| &overlay.names);
        let decode = |position| {
            let (i, changed) = position;
            (if changed { overlay } else { self.base.as_ref() }, i)
        };
        let mut matches: Vec<_> = base
            .into_iter()
            .map(|i| (i, false))
            .chain(delta.into_iter().map(|i| (i, true)))
            .collect();
        let compare_matches = |&a: &(u32, bool), &b: &(u32, bool)| {
            let (left, a) = decode(a);
            let (right, b) = decode(b);
            compare(left, a, right, b, options)
        };
        let first_batch = first_batch
            .min(matches.len())
            .min(limit.unwrap_or(u64::MAX) as usize);
        if first_batch < matches.len() {
            matches.select_nth_unstable_by(first_batch, compare_matches);
        }
        let (first, rest) = matches.split_at_mut(first_batch);
        for batch in [first, rest] {
            ensure!(!cancel.load(Relaxed), "Cancelled");
            batch.sort_unstable_by(compare_matches);
            for &position in batch.iter() {
                ensure!(!cancel.load(Relaxed), "Cancelled");
                let (names, i) = decode(position);
                if !send(names.entries[i as usize].id)? {
                    return Ok(true);
                }
            }
        }
        Ok(true)
    }

    fn stream_ordered(
        &self,
        order: &[u32],
        mut delta: Vec<u32>,
        options: &Options,
        cancel: &AtomicBool,
        mut matches: impl FnMut(usize) -> bool,
        mut send: impl FnMut(i64) -> Result<bool>,
    ) -> Result<()> {
        let overlay = self.overlay.as_ref().map(|overlay| &overlay.names);
        if let Some(overlay) = overlay {
            delta.sort_unstable_by(|&a, &b| compare(overlay, a, overlay, b, options));
        }
        let mut delta = delta.into_iter().peekable();
        for offset in 0..order.len() {
            if offset % 4096 == 0 {
                ensure!(!cancel.load(Relaxed), "Cancelled");
            }
            let i = order[if options.desc {
                order.len() - offset - 1
            } else {
                offset
            }];
            if !matches(i as usize) {
                continue;
            }
            if let Some(overlay) = overlay {
                while let Some(&j) = delta.peek()
                    && compare(overlay, j, &self.base, i, options).is_lt()
                {
                    if !send(overlay.entries[j as usize].id)? {
                        return Ok(());
                    }
                    delta.next();
                }
            }
            if !send(self.base.entries[i as usize].id)? {
                return Ok(());
            }
        }
        if let Some(overlay) = overlay {
            for j in delta {
                if !send(overlay.entries[j as usize].id)? {
                    break;
                }
            }
        }
        Ok(())
    }
}

struct Predicate<'a> {
    options: &'a Options,
    types: &'a FileTypes,
    finders: Vec<Finder<'a>>,
}

impl<'a> Predicate<'a> {
    fn new(query: &'a Query, options: &'a Options) -> Self {
        Self {
            options,
            types: &query.types,
            finders: query
                .words
                .iter()
                .map(|term| Finder::new(term.as_bytes()))
                .collect(),
        }
    }

    fn matches(&self, names: &Names, i: usize) -> bool {
        let entry = &names.entries[i];
        let folder = entry.attributes & 16 != 0;
        (!self.options.exclude_hidden || entry.attributes & 2 == 0)
            && self
                .finders
                .iter()
                .all(|finder| finder.find(names.name(i)).is_some())
            && (!self.options.exclude_dev
                || (names.directories[entry.directory as usize].excluded == 0
                    && (!folder || !std::str::from_utf8(names.name(i)).is_ok_and(dev_path))))
    }

    fn collect(&self, names: &Names, shadowed: &[usize], cancel: &AtomicBool) -> Result<Vec<u32>> {
        let types = SelectedTypes::new(self.types, &names.extensions);
        let mut found = Vec::new();
        if types.empty() {
            return Ok(found);
        }
        let mut start = 0;
        if names.entries.len() >= 4096
            && let Some(finder) = self
                .finders
                .iter()
                .max_by_key(|finder| finder.needle().len())
            && finder.needle().len() >= 3
        {
            // Scan contiguous name bytes for selective terms. Verify the hit fits
            // inside one filename, then skip to the next filename.
            let mut offset = 0;
            for attempt in 0..4096 {
                if attempt % 64 == 0 {
                    ensure!(!cancel.load(Relaxed), "Cancelled");
                }
                let Some(hit) = finder.find(&names.names[offset..]) else {
                    return Ok(found);
                };
                let hit = hit + offset;
                let i = start
                    + names.entries[start..].partition_point(|entry| (entry.end as usize) <= hit);
                offset = names.entries[i].end as usize;
                start = i + 1;
                if hit + finder.needle().len() <= offset
                    && shadowed.binary_search(&i).is_err()
                    && types.matches(&names.entries[i])
                    && self.matches(names, i)
                {
                    found.push(i as u32);
                }
            }
        }
        let mut shadowed = shadowed[shadowed.partition_point(|&i| i < start)..]
            .iter()
            .copied()
            .peekable();
        for i in start..names.entries.len() {
            if i % 4096 == 0 {
                ensure!(!cancel.load(Relaxed), "Cancelled");
            }
            if shadowed.next_if_eq(&i).is_none()
                && types.matches(&names.entries[i])
                && self.matches(names, i)
            {
                found.push(i as u32);
            }
        }
        Ok(found)
    }
}

pub(crate) struct Query {
    words: Vec<String>,
    types: FileTypes,
}

struct SelectedTypes {
    files: bool,
    folders: bool,
    extensions: Vec<bool>,
}

impl SelectedTypes {
    fn new(types: &FileTypes, dictionary: &Extensions) -> Self {
        let mut extensions = Vec::new();
        if !types.files {
            for ext in &types.extensions {
                if let Some(&id) = dictionary.ids.get(ext.as_str()) {
                    let id = id as usize;
                    if id >= extensions.len() {
                        extensions.resize(id + 1, false);
                    }
                    extensions[id] = true;
                }
            }
        }
        Self {
            files: types.files,
            folders: types.folders,
            extensions,
        }
    }

    fn empty(&self) -> bool {
        !self.files && !self.folders && self.extensions.is_empty()
    }

    fn matches(&self, entry: &Entry) -> bool {
        if entry.attributes & 16 != 0 {
            self.folders
        } else {
            self.files || self.extensions.get(entry.extension() as usize) == Some(&true)
        }
    }
}

fn compare(left: &Names, a: u32, right: &Names, b: u32, options: &Options) -> Ordering {
    let (a, b) = (a as usize, b as usize);
    let ae = &left.entries[a];
    let be = &right.entries[b];
    let order = match options.sort.as_str() {
        "path" => left.compare_path(a, right, b),
        "size" => ae
            .flag(HAS_SIZE)
            .then_some(ae.size)
            .cmp(&be.flag(HAS_SIZE).then_some(be.size)),
        "date" => ae
            .flag(HAS_DATE)
            .then_some(ae.modified)
            .cmp(&be.flag(HAS_DATE).then_some(be.modified)),
        _ => left.name(a).cmp(right.name(b)),
    }
    .then(ae.id.cmp(&be.id));
    if options.desc { order.reverse() } else { order }
}

#[derive(Clone)]
struct Base {
    revision: i64,
    names: Arc<Names>,
}

fn changed_ids(db: &Connection, previous: i64, revision: i64) -> Result<Option<Vec<i64>>> {
    if previous > revision || revision - previous > index::SEARCH_CHANGE_WINDOW {
        return Ok(None);
    }
    let mut stmt = db.prepare(
        "WITH RECURSIVE subtree(id) AS (
            SELECT id FROM search_changes WHERE seq>?1 AND subtree!=0
            UNION
            SELECT f.id FROM subtree s JOIN files f ON f.parent=s.id
            LIMIT ?2
         )
         SELECT id FROM search_changes WHERE seq>?1 UNION SELECT id FROM subtree ORDER BY id LIMIT ?2",
    )?;
    let ids = stmt
        .query_map((previous, MAX_OVERLAY + 1), |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((ids.len() <= MAX_OVERLAY).then_some(ids))
}

impl Cache {
    pub fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            stopped: AtomicBool::new(false),
            loading: AtomicBool::new(false),
            requested: AtomicBool::new(false),
            published: AtomicU64::new(0),
            state: Mutex::default(),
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
        let mut db = index::reader_at(config, &self.path)?;
        let mut revision = pin_snapshot(&db)?;
        let budget = memory_budget(config);
        if let Some(stamp) = revision {
            if self.state.lock().unwrap().reported == Some(stamp) {
                return Ok(());
            }
            if let Some(view) = self.existing_view(&db, stamp)? {
                self.state.lock().unwrap().reported = revision;
                report(self, view.count());
                return Ok(());
            }
            if let Some(view) = self.open_file(&db, stamp, budget)? {
                self.state.lock().unwrap().reported = revision;
                report(self, view.count());
                return Ok(());
            }
        }

        // Only one process builds the reusable file. Release the read snapshot
        // while waiting so the writer can checkpoint the WAL.
        let build_lock = if revision.is_some() {
            file::lock(&self.path).ok()
        } else {
            None
        };
        let build_lock = if let Some(lock) = build_lock {
            drop(db);
            loop {
                ensure!(!self.stopped.load(Relaxed), "Cancelled");
                match lock.try_lock() {
                    Ok(()) => break,
                    Err(std::fs::TryLockError::WouldBlock) => {
                        std::thread::sleep(std::time::Duration::from_millis(35))
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            db = index::reader_at(config, &self.path)?;
            revision = pin_snapshot(&db)?;
            if let Some(stamp) = revision
                && let Some(view) = self.open_file(&db, stamp, budget)?
            {
                self.state.lock().unwrap().reported = revision;
                report(self, view.count());
                return Ok(());
            }
            Some(lock)
        } else {
            None
        };
        db.progress_handler(
            4096,
            Some({
                let cache = self.clone();
                move || cache.stopped.load(Relaxed)
            }),
        );
        let count: u64 = db.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
        self.state.lock().unwrap().reported = revision;
        report(self, count);
        let Some(stamp) = revision else { return Ok(()) };
        if self.stopped.load(Relaxed) {
            return Ok(());
        }
        let names = Names::load(&db, count as usize, &self.stopped, budget)?;
        drop(db);
        let names = Arc::new(names);
        self.publish(
            Base {
                revision: stamp,
                names: names.clone(),
            },
            None,
        );
        names.prepare_path_order(&self.stopped);
        if build_lock.is_some() && !self.stopped.load(Relaxed) {
            file::save(&self.path, stamp, &names, &self.stopped)?;
        }
        Ok(())
    }

    fn open_file(&self, db: &Connection, revision: i64, budget: usize) -> Result<Option<View>> {
        let Some((stamp, names)) = file::latest(&self.path, revision, budget) else {
            return Ok(None);
        };
        let base = Base {
            revision: stamp,
            names: Arc::new(names),
        };
        let view = View::with_changes(&base, db, revision, None)?;
        if let Some(view) = &view {
            self.publish(base, Some(view.clone()));
        }
        Ok(view)
    }

    fn publish(&self, base: Base, view: Option<View>) {
        if !self.stopped.load(Relaxed) {
            let mut state = self.state.lock().unwrap();
            state.base = Some(base);
            state.view = view;
            self.published.fetch_add(1, Release);
        }
    }

    fn existing_view(&self, db: &Connection, revision: i64) -> Result<Option<View>> {
        let state = self.state.lock().unwrap();
        if let Some(view) = &state.view
            && view.revision == revision
        {
            return Ok(Some(view.clone()));
        }
        let Some(base) = state.base.clone() else {
            return Ok(None);
        };
        let previous = state.view.clone();
        drop(state);
        let view = View::with_changes(&base, db, revision, previous.as_ref())?;
        if let Some(view) = &view {
            let mut state = self.state.lock().unwrap();
            if state
                .base
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&current.names, &base.names))
                && state
                    .view
                    .as_ref()
                    .is_none_or(|current| current.revision < revision)
            {
                state.view = Some(view.clone());
            }
        }
        Ok(view)
    }

    pub fn begin(&self, db: &Connection) -> Result<Option<View>> {
        let revision = pin_snapshot(db)?;
        if !self.stopped.load(Relaxed)
            && let Some(revision) = revision
        {
            return Ok(self.existing_view(db, revision).unwrap_or(None));
        }
        Ok(None)
    }
}

pub(crate) struct Preheat(std::sync::Weak<Cache>);

impl Drop for Preheat {
    fn drop(&mut self) {
        if let Some(cache) = self.0.upgrade() {
            cache.stop();
        }
    }
}

pub(crate) fn preheat(config: Config) -> Option<Preheat> {
    let path = index::active(&config).ok()?;
    let db = index::reader_at(&config, &path).ok()?;
    let revision = index::search_revision(&db).ok()??;
    if file::has_recent_file(&path, revision, MAX_OVERLAY as i64) {
        return None;
    }
    let cache = Cache::new(path);
    cache.warm(config, |_, _| {});
    Some(Preheat(Arc::downgrade(&cache)))
}

pub(crate) fn prepare(config: &Config, path: PathBuf) -> Result<()> {
    let _cleanup = index::ReaderCleanup(config);
    Cache::new(path).load(config, |_, _| {})
}

pub(crate) fn saved_view(db: &Connection, path: &std::path::Path, config: &Config) -> Option<View> {
    let revision = index::search_revision(db).ok()??;
    let (stamp, names) = file::latest(path, revision, memory_budget(config))?;
    let base = Base {
        revision: stamp,
        names: Arc::new(names),
    };
    View::with_changes(&base, db, revision, None).ok().flatten()
}

fn pin_snapshot(db: &Connection) -> Result<Option<i64>> {
    db.execute_batch("BEGIN")?;
    index::search_revision(db)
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

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Entry {
    id: i64,
    size: i64,
    modified: i64,
    end: u32,
    directory: u32,
    attributes: u32,
    flags: u32,
}

impl Entry {
    fn flag(&self, bit: u32) -> bool {
        self.flags & bit != 0
    }

    fn extension(&self) -> u32 {
        self.flags >> EXTENSION_SHIFT
    }

    fn set_extension(&mut self, id: u32) {
        self.flags = (self.flags & ((1 << EXTENSION_SHIFT) - 1)) | (id << EXTENSION_SHIFT);
    }
}

const ALT_NAME: u32 = 1;
const HAS_SIZE: u32 = 2;
const HAS_DATE: u32 = 4;
const EXTENSION_SHIFT: u32 = 3;

#[derive(Default)]
struct Extensions {
    ids: HashMap<Arc<str>, u32>,
    names: Vec<Arc<str>>,
    bytes: usize,
}

impl Extensions {
    fn intern(&mut self, value: Option<&str>) -> Result<u32> {
        let Some(value) = value else { return Ok(0) };
        if let Some(&id) = self.ids.get(value) {
            return Ok(id);
        }
        let id = u32::try_from(self.names.len() + 1)?;
        ensure!(
            id <= u32::MAX >> EXTENSION_SHIFT,
            "Too many extensions in search cache"
        );
        self.bytes += value.len() + 64;
        ensure!(
            self.bytes <= 32 * 1024 * 1024,
            "Extension dictionary exceeds memory budget"
        );
        let value = Arc::<str>::from(value);
        self.ids.insert(value.clone(), id);
        self.names.push(value);
        Ok(id)
    }

    fn name(&self, id: u32) -> Option<&str> {
        self.names
            .get(id.checked_sub(1)? as usize)
            .map(AsRef::as_ref)
    }
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Directory {
    end: u32,
    excluded: u32,
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct AlternateName {
    id: i64,
    end: u32,
    start: u32,
}

pub(crate) struct Names {
    entries: Data<Entry>,
    names: Data<u8>,
    directories: Data<Directory>,
    prefixes: Data<u8>,
    path_names: Data<AlternateName>,
    path_bytes: Data<u8>,
    extensions: Extensions,
    stored_attributes: bool,
    path_order: OnceLock<Data<u32>>,
}

impl Names {
    fn load(db: &Connection, count: usize, cancel: &AtomicBool, budget: usize) -> Result<Self> {
        ensure!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))?
                == index::VERSION,
            "Search cache requires the current index format"
        );
        let entry_bytes = count.saturating_mul(size_of::<Entry>() + size_of::<u32>());
        ensure!(entry_bytes < budget, "Search cache exceeds memory budget");
        let mut directories = vec![Directory {
            end: 0,
            excluded: 0,
        }];
        let mut prefixes = Vec::new();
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
            let prefix = path.trim_end_matches('\\');
            directory_bytes += prefix.len() + 1 + std::mem::size_of::<Directory>() * 2 + 48;
            ensure!(
                directory_bytes < budget - entry_bytes,
                "Search cache exceeds memory budget"
            );
            slots.insert(id, u32::try_from(directories.len())?);
            prefixes.extend_from_slice(prefix.as_bytes());
            prefixes.push(b'\\');
            directories.push(Directory {
                end: u32::try_from(prefixes.len())?,
                excluded: dev_path(path).into(),
            });
        }
        drop(rows);
        drop(dirs);

        let mut cache = Self::new(index::has_stored_attributes(db)?);
        cache.directories = directories.into();
        cache.prefixes = prefixes.into();
        cache.entries.vec().try_reserve_exact(count)?;
        let name_budget = (budget - entry_bytes - directory_bytes).min(u32::MAX as usize);
        cache
            .names
            .vec()
            .try_reserve_exact(count.saturating_mul(18).min(name_budget))?;
        let mut stmt = db.prepare(
            "SELECT id,parent,attr,raw,display,norm,size,mtime,ext FROM files ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
        let mut alternate_bytes = 0usize;
        while let Some(row) = rows.next()? {
            if cache.entries.len() % 4096 == 0 {
                ensure!(!cancel.load(Relaxed), "Cancelled");
            }
            let parent: i64 = row.get(1)?;
            let directory = *slots
                .get(&parent)
                .ok_or_else(|| anyhow::anyhow!("Missing parent"))?;
            cache.push_row(row, directory, name_budget, &mut alternate_bytes)?;
        }
        Ok(cache)
    }

    fn new(stored_attributes: bool) -> Self {
        Self {
            entries: Vec::new().into(),
            names: Vec::new().into(),
            directories: vec![Directory {
                end: 0,
                excluded: 0,
            }]
            .into(),
            prefixes: Vec::new().into(),
            path_names: Vec::new().into(),
            path_bytes: Vec::new().into(),
            extensions: Extensions::default(),
            stored_attributes,
            path_order: OnceLock::new(),
        }
    }

    fn load_changes(
        db: &Connection,
        ids: &[i64],
        previous: Option<&Overlay>,
        updates: &[i64],
        stored_attributes: bool,
    ) -> Result<Self> {
        let mut names = Self::new(stored_attributes);
        let mut slots = HashMap::from([(0, 0)]);
        let mut stmt = db.prepare(
            "SELECT id,parent,attr,raw,display,norm,size,mtime,ext FROM files WHERE id=?",
        )?;
        let mut ancestors =
            db.prepare("SELECT parent,lower(name) FROM files WHERE id=? AND (attr&16)!=0")?;
        let mut alternate_bytes = 0;
        let mut old_directories = HashMap::from([(0, 0)]);
        let mut updates = updates.iter().copied().peekable();
        for &id in ids {
            if updates.next_if_eq(&id).is_none()
                && let Some(old) = previous
            {
                if let Some(i) = old.names.position(id) {
                    names.copy_entry(&old.names, i, &mut old_directories)?;
                }
                continue;
            }
            let mut rows = stmt.query([id])?;
            let Some(row) = rows.next()? else { continue };
            let parent: i64 = row.get(1)?;
            let directory = names.directory(parent, &mut slots, &mut ancestors)?;
            names.push_row(row, directory, 128 * 1024 * 1024, &mut alternate_bytes)?;
        }
        Ok(names)
    }

    fn copy_entry(
        &mut self,
        old: &Self,
        i: usize,
        directories: &mut HashMap<u32, u32>,
    ) -> Result<()> {
        let mut entry = old.entries[i];
        entry.set_extension(
            self.extensions
                .intern(old.extensions.name(entry.extension()))?,
        );
        entry.directory = match directories.entry(entry.directory) {
            std::collections::hash_map::Entry::Occupied(slot) => *slot.get(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let previous = *slot.key();
                self.prefixes.vec().extend_from_slice(old.prefix(previous));
                let next = u32::try_from(self.directories.len())?;
                self.directories.vec().push(Directory {
                    end: u32::try_from(self.prefixes.len())?,
                    excluded: old.directories[previous as usize].excluded,
                });
                *slot.insert(next)
            }
        };
        self.names.vec().extend_from_slice(old.name(i));
        entry.end = u32::try_from(self.names.len())?;
        if entry.flag(ALT_NAME) {
            let start = u32::try_from(self.path_bytes.len())?;
            self.path_bytes.vec().extend_from_slice(old.path_name(i));
            self.path_names.vec().push(AlternateName {
                id: entry.id,
                start,
                end: u32::try_from(self.path_bytes.len())?,
            });
        }
        self.entries.vec().push(entry);
        Ok(())
    }

    fn directory(
        &mut self,
        id: i64,
        known: &mut HashMap<i64, u32>,
        ancestors: &mut rusqlite::Statement<'_>,
    ) -> Result<u32> {
        let mut parents = Vec::new();
        let mut current = id;
        while !known.contains_key(&current) {
            ensure!(parents.len() < 16384, "Invalid parent chain");
            let (parent, name): (i64, String) =
                ancestors.query_row([current], |row| Ok((row.get(0)?, row.get(1)?)))?;
            parents.push((current, name));
            current = parent;
        }
        let mut slot = known[&current];
        let mut prefix = self.prefix(slot).to_vec();
        while let Some((id, name)) = parents.pop() {
            prefix.extend_from_slice(name.trim_end_matches('\\').as_bytes());
            let excluded = dev_path(std::str::from_utf8(&prefix)?).into();
            prefix.push(b'\\');
            self.prefixes.vec().extend_from_slice(&prefix);
            slot = u32::try_from(self.directories.len())?;
            self.directories.vec().push(Directory {
                end: u32::try_from(self.prefixes.len())?,
                excluded,
            });
            known.insert(id, slot);
        }
        Ok(slot)
    }

    fn position(&self, id: i64) -> Option<usize> {
        self.entries
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
    }

    fn prepare_path_order(&self, cancel: &AtomicBool) {
        if cancel.load(Relaxed) {
            return;
        }
        self.path_order.get_or_init(|| {
            let mut order: Vec<_> = (0..self.entries.len() as u32).collect();
            order.sort_unstable_by(|&a, &b| {
                self.compare_path(a as usize, self, b as usize)
                    .then(a.cmp(&b))
            });
            order.into()
        });
    }

    fn prefix(&self, slot: u32) -> &[u8] {
        let slot = slot as usize;
        let start = slot
            .checked_sub(1)
            .map_or(0, |prev| self.directories[prev].end as usize);
        &self.prefixes[start..self.directories[slot].end as usize]
    }

    fn push_row(
        &mut self,
        row: &rusqlite::Row<'_>,
        directory: u32,
        name_budget: usize,
        alternate_bytes: &mut usize,
    ) -> Result<()> {
        let name = match row.get_ref(4)? {
            ValueRef::Text(display) => display,
            _ => row.get_ref(3)?.as_blob()?,
        };
        let normalized = match row.get_ref(5)? {
            ValueRef::Text(folded) => Some(folded),
            _ => None,
        };
        let id = row.get(0)?;
        let names = self.names.vec();
        let start = names.len();
        let folded = normalized.unwrap_or(name);
        let end = start + folded.len();
        if end > names.capacity() {
            let capacity = (names.capacity() + (names.capacity() / 4).max(1024 * 1024))
                .max(end)
                .min(name_budget.saturating_sub(*alternate_bytes));
            ensure!(capacity >= end, "Search cache exceeds memory budget");
            names.try_reserve_exact(capacity - names.len())?;
        }
        names.extend_from_slice(folded);
        if normalized.is_none() {
            names[start..end].make_ascii_lowercase();
        } else {
            // Name sort uses Unicode folding. SQLite's path collation only folds ASCII.
            *alternate_bytes += name.len() + 40;
            ensure!(
                *alternate_bytes <= name_budget - names.capacity(),
                "Search cache exceeds memory budget"
            );
            let start = self.path_bytes.len();
            self.path_bytes.vec().extend_from_slice(name);
            self.path_bytes.vec()[start..].make_ascii_lowercase();
            self.path_names.vec().push(AlternateName {
                id,
                start: u32::try_from(start)?,
                end: u32::try_from(self.path_bytes.len())?,
            });
        }
        let size: Option<i64> = row.get(6)?;
        let modified: Option<i64> = row.get(7)?;
        let extension = match row.get_ref(8)? {
            ValueRef::Null => None,
            value => Some(value.as_str()?),
        };
        let mut entry = Entry {
            id,
            size: size.unwrap_or_default(),
            modified: modified.unwrap_or_default(),
            end: u32::try_from(end)?,
            directory,
            attributes: row.get(2)?,
            flags: u32::from(normalized.is_some()) * ALT_NAME
                | u32::from(size.is_some()) * HAS_SIZE
                | u32::from(modified.is_some()) * HAS_DATE,
        };
        entry.set_extension(self.extensions.intern(extension)?);
        self.entries.vec().push(entry);
        Ok(())
    }

    fn supports(query: &str, options: &Options) -> bool {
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
            && query.len() <= 16384
    }

    // A simple literal query uses the same tokenization and fold as the SQL
    // planner. Operators and advanced options continue through that planner.
    pub fn query(query: &str, options: &Options) -> Option<Query> {
        if !Self::supports(query, options) {
            return None;
        }
        let terms = search::words(query).ok()?;
        if terms.len() > 128 {
            return None;
        }
        let mut types = FileTypes::from_filters(&options.files).ok()?;
        let mut words = Vec::new();
        for term in terms {
            if term.eq_ignore_ascii_case("and") {
                continue;
            }
            if let Some((key, value)) = term.split_once(':')
                && key.eq_ignore_ascii_case("ext")
            {
                types.restrict_extensions(value);
            } else if term.contains([':', '*', '?', '\0'])
                || term.starts_with('!')
                || term == "|"
                || ["or", "not"]
                    .iter()
                    .any(|word| term.eq_ignore_ascii_case(word))
            {
                return None;
            } else {
                words.push(term.to_lowercase());
            }
        }
        Some(Query { words, types })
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
        if entry.flag(ALT_NAME) {
            let pos = self
                .path_names
                .binary_search_by_key(&entry.id, |name| name.id)
                .unwrap();
            let range = self.path_names[pos];
            &self.path_bytes[range.start as usize..range.end as usize]
        } else {
            self.name(i)
        }
    }

    fn compare_path(&self, a: usize, other: &Self, b: usize) -> Ordering {
        let left = self.entries[a].directory;
        let right = other.entries[b].directory;
        let an = self.path_name(a);
        let bn = other.path_name(b);
        if left == right && std::ptr::eq(self, other) {
            return an.cmp(bn);
        }
        let ap = self.prefix(left);
        let bp = other.prefix(right);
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
    use crate::search::FileFilter;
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
        add(&db, root, "report.PDF", 0);
        add(&db, root, "report.DOCX", 0);
        add(&db, root, "report.Σ", 0);
        add(&db, root, "report.pdf.backup", 0);
        add(&db, root, "report.pdf", 16);
        add(&db, root, ".pdf", 0);
        let count = db
            .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
            .unwrap();
        let names = Names::load(&db, count, &Default::default(), 32 * 1024 * 1024).unwrap();
        names.prepare_path_order(&Default::default());
        let cache = View {
            base: Arc::new(names),
            overlay: None,
            revision: 0,
        };
        for query in [
            "",
            "report",
            "REPORT txt",
            "\"report a\"",
            "équipe",
            "숨김",
            "missing",
            "ext:.pdf;txt",
            "report AND ext:docx;pdf ext:pdf",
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
                    Options {
                        files: vec![FileFilter::Text, FileFilter::Office],
                        exclude_dev: true,
                        exclude_hidden: true,
                        ..Default::default()
                    },
                    Options {
                        files: vec![FileFilter::Folders, FileFilter::Pdf],
                        ..Default::default()
                    },
                    Options {
                        files: vec![FileFilter::Files, FileFilter::Pdf],
                        ..Default::default()
                    },
                    Options {
                        files: vec![FileFilter::Custom("*.PDF; .σ; backup".into())],
                        ..Default::default()
                    },
                    Options {
                        files: vec![FileFilter::Pdf, FileFilter::Custom(" ".into())],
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
                    let parsed = Names::query(query, &opt).unwrap();
                    let mut actual = Vec::new();
                    assert!(
                        cache
                            .stream(&parsed, &opt, &Default::default(), 2, None, |id| {
                                actual.push(id);
                                Ok(())
                            })
                            .unwrap()
                    );
                    assert_eq!(actual, sql, "{query:?} sorted by {sort}, desc={desc}");
                }
            }
        }
        let invalid = Options {
            files: vec![FileFilter::Custom("*".into())],
            ..Default::default()
        };
        assert!(Names::query("report", &invalid).is_none());
        assert!(search::plan(&db, "report", &invalid, None).is_err());
    }

    #[test]
    fn persisted_base_is_reused_and_transactions_overlay_only_changed_entries() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        let writer = Connection::open(&path).unwrap();
        index::schema(&writer).unwrap();
        index::finish(&writer, false).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        let root = add(&writer, 0, r"C:\", 16);
        let folder = add(&writer, root, "old-folder", 16);
        let kept = add(&writer, folder, "keep.txt", 0);
        let removed = add(&writer, root, "removed.txt", 0);
        index::enable_search_changes(&writer).unwrap();
        let config = Config::default();
        let legacy = path.with_extension("db.search-0");
        std::fs::write(&legacy, b"old search format").unwrap();
        let cache = Cache::new(path.clone());
        cache
            .load(&config, |_, count| assert_eq!(count, 4))
            .unwrap();
        assert_eq!(cache.publication(), 1);
        assert!(!legacy.exists());
        let old = index::reader_at(&config, &path).unwrap();
        let old_names = cache.begin(&old).unwrap().unwrap();
        index::relocate(&writer, folder, root, OsStr::new("new-folder")).unwrap();
        index::relocate(&writer, kept, folder, OsStr::new("keep.pdf")).unwrap();
        let added = add(&writer, root, "new-file.txt", 0);
        index::remove(&writer, removed).unwrap();
        let fresh = index::reader_at(&config, &path).unwrap();
        let new_names = cache.begin(&fresh).unwrap().unwrap();
        assert!(Arc::ptr_eq(&old_names.base, &new_names.base));
        assert_eq!(new_names.count(), 4);
        assert!(new_names.find(removed).is_none());
        assert!(new_names.find(added).is_some());
        let (names, kept_position) = new_names.find(kept).unwrap();
        assert_eq!(
            names.prefix(names.entries[kept_position].directory),
            br"c:\new-folder\"
        );
        cache
            .load(&config, |_, count| assert_eq!(count, 4))
            .unwrap();
        assert_eq!(cache.publication(), 1);
        let reopened = Cache::new(path.clone());
        reopened
            .load(&config, |_, count| assert_eq!(count, 4))
            .unwrap();
        let reader = index::reader_at(&config, &path).unwrap();
        let mapped = reopened.begin(&reader).unwrap().unwrap();
        assert!(matches!(mapped.base.entries, Data::Mapped(..)));
        assert_eq!(mapped.count(), 4);
        assert!(mapped.find(removed).is_none());
        assert!(mapped.find(added).is_some());
        for (filter, expected) in [(FileFilter::Text, vec![]), (FileFilter::Pdf, vec![kept])] {
            let options = Options {
                files: vec![filter],
                ..Default::default()
            };
            let parsed = Names::query("keep", &options).unwrap();
            let mut hits = Vec::new();
            mapped
                .stream(&parsed, &options, &Default::default(), 48, None, |id| {
                    hits.push(id);
                    Ok(())
                })
                .unwrap();
            assert_eq!(hits, expected);
        }
        for (term, options, affects) in [
            ("unrelated", Options::default(), false),
            ("removed", Options::default(), true),
            ("new-file", Options::default(), true),
            (
                "new-file",
                Options {
                    files: vec![FileFilter::Pdf],
                    ..Default::default()
                },
                false,
            ),
            (
                "new-file",
                Options {
                    files: vec![FileFilter::Text],
                    ..Default::default()
                },
                true,
            ),
        ] {
            let query = Names::query(term, &options).unwrap();
            assert_eq!(
                mapped
                    .affects_results(&old_names, &reader, &query, &options)
                    .unwrap(),
                affects
            );
        }
    }

    #[test]
    fn selective_and_broad_searches_match_exact_sorted_results() {
        let mut db = Connection::open_in_memory().unwrap();
        index::schema(&db).unwrap();
        let tx = db.transaction().unwrap();
        let parent = add(&tx, 0, r"C:\", 16);
        for i in (0..20_000).rev() {
            add(&tx, parent, &format!("report-{i:05}.txt"), 0);
        }
        add(&tx, parent, "ab", 0);
        add(&tx, parent, "aba", 0);
        add(&tx, parent, "ababa", 0);
        index::finish(&tx, false).unwrap();
        index::enable_search_changes(&tx).unwrap();
        tx.commit().unwrap();
        let names = Names::load(&db, 20_004, &Default::default(), 32 * 1024 * 1024).unwrap();
        names.prepare_path_order(&Default::default());
        let base = Base {
            names: Arc::new(names),
            revision: 0,
        };
        add(&db, parent, "report-00000-NEW.txt", 0);
        let view = View::with_changes(&base, &db, 1, None).unwrap().unwrap();
        for (term, desc, limit) in [
            ("ababa", false, None),
            ("report", false, Some(48)),
            ("report", true, Some(48)),
            ("report", false, Some(0)),
            ("", false, Some(48)),
            ("ext:txt", true, Some(48)),
        ] {
            let options = Options {
                sort: "path".into(),
                desc,
                ..Default::default()
            };
            let plan = search::plan(&db, term, &options, limit).unwrap();
            let mut sql = Vec::new();
            search::stream(&db, &plan, Default::default(), |id| {
                sql.push(id);
                Ok(())
            })
            .unwrap();
            let mut cached = Vec::new();
            let query = Names::query(term, &options).unwrap();
            view.stream(&query, &options, &Default::default(), 48, limit, |id| {
                cached.push(id);
                Ok(())
            })
            .unwrap();
            assert_eq!(cached, sql, "{term} desc={desc} limit={limit:?}");
        }
    }
}
