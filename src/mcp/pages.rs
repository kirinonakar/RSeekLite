use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const IDLE: Duration = Duration::from_secs(120);
const MAX_SESSIONS: usize = 4;
const MAX_RESULTS: usize = 100_000;
const MAX_SPOOL: u64 = 64 << 20;
pub(super) const PAGE_BYTES: usize = 512 << 10;

#[derive(Debug)]
pub(super) struct Full;

impl std::fmt::Display for Full {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Search result spool is full")
    }
}
impl std::error::Error for Full {}

pub(super) struct Revision {
    pub generation: String,
    pub revision: Option<i64>,
}

struct State {
    file: File,
    positions: Vec<u64>,
    end: u64,
    revision: Option<Revision>,
    result: Option<Result<u64>>,
    last_used: Instant,
}

pub(super) struct Snapshot {
    id: String,
    tool: &'static str,
    state: Mutex<State>,
    changed: Condvar,
    pub cancel: Arc<AtomicBool>,
}

impl Snapshot {
    pub fn set_revision(&self, revision: Revision) {
        self.state.lock().unwrap().revision = Some(revision);
    }

    pub fn push(&self, item: &Value) -> Result<()> {
        let record = serde_json::to_vec(item)?;
        ensure!(
            record.len() <= PAGE_BYTES,
            "Search result exceeds the page size"
        );
        let mut s = self.state.lock().unwrap();
        let start = s.end;
        let end = start + 4 + record.len() as u64;
        if s.positions.len() == MAX_RESULTS || end > MAX_SPOOL {
            return Err(Full.into());
        }
        s.file.seek(SeekFrom::Start(start))?;
        s.file.write_all(&(record.len() as u32).to_le_bytes())?;
        s.file.write_all(&record)?;
        s.positions.push(start);
        s.end = end;
        self.changed.notify_all();
        Ok(())
    }

    pub fn finish(&self, result: Result<u64>) {
        self.state.lock().unwrap().result = Some(result);
        self.changed.notify_all();
    }

    pub fn page(&self, offset: usize, limit: usize, cancel: &AtomicBool) -> Result<Value> {
        let start = Instant::now();
        let mut records = Vec::with_capacity(limit);
        let mut bytes = 0;
        let mut s = self.state.lock().unwrap();
        ensure!(
            offset <= s.positions.len(),
            "Invalid search cursor position"
        );
        let (next, truncated) = loop {
            ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
            ensure!(
                !self.cancel.load(Ordering::Relaxed),
                "Search cursor expired"
            );
            s.last_used = Instant::now();
            let index = offset + records.len();
            if let Some(&pos) = s.positions.get(index) {
                if records.len() == limit || bytes >= PAGE_BYTES {
                    break (Some(index), false);
                }
                s.file.seek(SeekFrom::Start(pos))?;
                let mut size = [0; 4];
                s.file.read_exact(&mut size)?;
                let size = u32::from_le_bytes(size) as usize;
                ensure!(size <= PAGE_BYTES, "Invalid search result spool");
                if bytes + size > PAGE_BYTES && !records.is_empty() {
                    break (Some(index), false);
                }
                let mut record = vec![0; size];
                s.file.read_exact(&mut record)?;
                records.push(serde_json::from_slice::<Value>(&record)?);
                bytes += size;
            } else if let Some(result) = &s.result {
                match result {
                    Ok(_) => break (None, false),
                    Err(error) if error.is::<Full>() => break (None, true),
                    Err(error) => anyhow::bail!("{error:#}"),
                }
            } else {
                (s, _) = self
                    .changed
                    .wait_timeout(s, Duration::from_millis(25))
                    .unwrap();
            }
        };
        let revision = s
            .revision
            .as_ref()
            .context("Search snapshot has no index revision")?;
        Ok(json!({
            "results": records,
            "next_cursor": next.map(|index| format!("{}:{index}", self.id)),
            "next_offset": next,
            "index_generation": revision.generation,
            "index_revision": revision.revision,
            "skipped_files": s.result.as_ref().and_then(|r| r.as_ref().ok()),
            "truncated": truncated,
            "elapsed_ms": start.elapsed().as_secs_f64() * 1000.0
        }))
    }
}

#[derive(Default)]
pub(super) struct Sessions {
    store: Mutex<SessionStore>,
}

#[derive(Default)]
struct SessionStore {
    counter: u64,
    entries: HashMap<String, Arc<Snapshot>>,
}

impl Sessions {
    pub fn start(&self, tool: &'static str) -> Result<Arc<Snapshot>> {
        let mut store = self.store.lock().unwrap();
        if store.entries.len() >= MAX_SESSIONS {
            let oldest = store
                .entries
                .values()
                .filter_map(|snapshot| {
                    let state = snapshot.state.lock().unwrap();
                    state
                        .result
                        .is_some()
                        .then_some((state.last_used, snapshot.id.clone()))
                })
                .min()
                .map(|(_, id)| id)
                .context("Too many active search cursors")?;
            if let Some(snapshot) = store.entries.remove(&oldest) {
                snapshot.cancel.store(true, Ordering::Relaxed);
            }
        }
        store.counter += 1;
        let created = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let snapshot = Arc::new(Snapshot {
            id: format!("{created:x}-{:x}-{:x}", std::process::id(), store.counter),
            tool,
            state: Mutex::new(State {
                file: tempfile::tempfile_in(crate::index::scratch()?)?,
                positions: Vec::new(),
                end: 0,
                revision: None,
                last_used: Instant::now(),
                result: None,
            }),
            changed: Condvar::new(),
            cancel: Arc::default(),
        });
        store.entries.insert(snapshot.id.clone(), snapshot.clone());
        Ok(snapshot)
    }

    pub fn page(
        &self,
        tool: &str,
        cursor: &str,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        ensure!(cursor.len() <= 80, "Invalid search cursor");
        let (id, position) = cursor.split_once(':').context("Invalid search cursor")?;
        let position = position.parse::<usize>()?;
        let snapshot = self
            .store
            .lock()
            .unwrap()
            .entries
            .get(id)
            .filter(|snapshot| snapshot.tool == tool)
            .cloned()
            .context("Search cursor expired or belongs to a different tool")?;
        snapshot.page(position, limit, cancel)
    }

    pub fn remove(&self, snapshot: &Snapshot) {
        snapshot.cancel.store(true, Ordering::Relaxed);
        self.store.lock().unwrap().entries.remove(&snapshot.id);
    }

    pub fn reap(&self) -> Option<Duration> {
        let mut next = None;
        self.store.lock().unwrap().entries.retain(|_, snapshot| {
            let left = IDLE.saturating_sub(snapshot.state.lock().unwrap().last_used.elapsed());
            if left.is_zero() {
                snapshot.cancel.store(true, Ordering::Relaxed);
                false
            } else {
                next = Some(next.map_or(left, |wait: Duration| wait.min(left)));
                true
            }
        });
        next
    }

    pub fn clear(&self) {
        for (_, snapshot) in self.store.lock().unwrap().entries.drain() {
            snapshot.cancel.store(true, Ordering::Relaxed);
        }
    }
}
