//! Manage the lifetime of the filename cache and publish revision-consistent views.
use crate::{config::Config, index};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{AcqRel, Acquire, Relaxed, Release},
        },
    },
    time::{Duration, Instant},
};

mod incremental;
mod names;
mod predicate;
mod query;
mod view;

#[cfg(test)]
mod tests;

pub(crate) use names::Names;
use names::file;
pub(crate) use names::file::version_path as saved_mapping_path;
pub(crate) use query::Query;
pub(crate) use view::View;
use view::{Base, MAX_OVERLAY};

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
    retry_at: Option<Instant>,
}

#[derive(Debug)]
struct MemoryBudget;

impl std::fmt::Display for MemoryBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Search cache exceeds memory budget")
    }
}
impl std::error::Error for MemoryBudget {}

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

    pub fn retry_due(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .retry_at
            .is_some_and(|at| Instant::now() >= at)
    }

    pub fn warm(self: &Arc<Self>, config: Config, report: fn(&Arc<Self>, u64, &Connection)) {
        self.requested.store(true, Release);
        if self.stopped.load(Relaxed) || self.loading.swap(true, AcqRel) {
            return;
        }
        let cache = self.clone();
        std::thread::spawn(move || {
            let _cleanup = index::ReaderCleanup(&config);
            loop {
                cache.requested.store(false, Release);
                let before = cache.publication();
                if cache.load(&config, report).is_err() && before == cache.publication() {
                    // Failures opening the reader or locking the cache can occur
                    // before Names::load sets a more specific retry time.
                    let mut state = cache.state.lock().unwrap();
                    let at = Instant::now() + Duration::from_secs(2);
                    state.retry_at = Some(state.retry_at.map_or(at, |current| current.max(at)));
                }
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

    fn load(
        self: &Arc<Self>,
        config: &Config,
        report: impl FnOnce(&Arc<Self>, u64, &Connection),
    ) -> Result<()> {
        self.load_with_budget(config, memory_budget(config), report)
    }

    fn load_with_budget(
        self: &Arc<Self>,
        config: &Config,
        budget: usize,
        report: impl FnOnce(&Arc<Self>, u64, &Connection),
    ) -> Result<()> {
        let report_once = |revision: Option<i64>, count, db: &Connection| {
            let mut state = self.state.lock().unwrap();
            if revision.is_none() || state.reported != revision {
                state.reported = revision;
                drop(state);
                report(self, count, db);
            }
        };
        let mut db = index::reader_at(config, &self.path)?;
        let mut revision = pin_snapshot(&db)?;
        if let Some(stamp) = revision {
            if let Some(view) = self.existing_view(&db, stamp)? {
                self.state.lock().unwrap().retry_at = None;
                report_once(revision, view.count(), &db);
                return Ok(());
            }
            if let Some(view) = self.open_file(&db, stamp, budget)? {
                report_once(revision, view.count(), &db);
                return Ok(());
            }
            // A new revision still needs a fresh count during the cooldown.
            let state = self.state.lock().unwrap();
            if state.retry_at.is_some_and(|at| Instant::now() < at) {
                if state.reported != revision {
                    drop(state);
                    let count = db.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
                    report_once(revision, count, &db);
                }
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
                report_once(revision, view.count(), &db);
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
        report_once(revision, count, &db);
        let Some(stamp) = revision else { return Ok(()) };
        if self.stopped.load(Relaxed) {
            return Ok(());
        }
        let names =
            Names::load(&db, count as usize, &self.stopped, budget).inspect_err(|error| {
                let memory =
                    error.is::<MemoryBudget>() || error.is::<std::collections::TryReserveError>();
                let delay = Duration::from_secs(if memory { 60 } else { 2 });
                self.state.lock().unwrap().retry_at = Some(Instant::now() + delay);
            })?;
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
            state.retry_at = None;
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

    pub(crate) fn saved_view(&self, db: &Connection, config: &Config) -> Option<View> {
        let revision = index::search_revision(db).ok()??;
        self.existing_view(db, revision).ok().flatten().or_else(|| {
            self.open_file(db, revision, memory_budget(config))
                .ok()
                .flatten()
        })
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
    let (path, db) = index::active_reader(&config).ok()?;
    let revision = index::search_revision(&db).ok()??;
    if file::has_recent_file(&path, revision, MAX_OVERLAY as i64) {
        return None;
    }
    let cache = Cache::new(path);
    cache.warm(config, |_, _, _| {});
    Some(Preheat(Arc::downgrade(&cache)))
}

pub(crate) fn prepare(config: &Config, path: PathBuf) -> Result<()> {
    let _cleanup = index::ReaderCleanup(config);
    Cache::new(path).load(config, |_, _, _| {})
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
