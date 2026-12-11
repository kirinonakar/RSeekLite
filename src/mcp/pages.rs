use crate::search::SearchStats;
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
pub(super) const PAGE_WAIT: Duration = Duration::from_secs(2);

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
    result: Option<Result<SearchStats>>,
    last_used: Instant,
}

pub(super) struct Snapshot {
    id: String,
    tool: &'static str,
    as_completed: bool,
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
        ensure!(!self.cancel.load(Ordering::Relaxed), "Search cursor closed");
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

    pub fn finish(&self, result: Result<SearchStats>) {
        self.state.lock().unwrap().result = Some(result);
        self.changed.notify_all();
    }

    pub fn page(
        &self,
        offset: usize,
        limit: usize,
        cancel: &AtomicBool,
        start: Instant,
    ) -> Result<Value> {
        let deadline = start + PAGE_WAIT;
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
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || (self.as_completed && !records.is_empty()) {
                    break (Some(index), false);
                }
                (s, _) = self
                    .changed
                    .wait_timeout(s, left.min(Duration::from_millis(25)))
                    .unwrap();
            }
        };
        let stats = s.result.as_ref().and_then(|r| r.as_ref().ok());
        Ok(json!({
            "results": records,
            "next_cursor": next.map(|index| format!("{}:{index}", self.id)),
            // Completion order is stable only inside this snapshot.
            "next_offset": next.filter(|_| !self.as_completed),
            "index_generation": s.revision.as_ref().map(|revision| &revision.generation),
            "index_revision": s.revision.as_ref().and_then(|revision| revision.revision),
            "search_in_progress": s.result.is_none(),
            "skipped_files": stats.map(|s| s.skipped),
            "timed_out_files": stats.map(|s| s.timed_out),
            "search_engine": stats.map(|s| s.engine()),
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

fn parse_cursor(cursor: &str) -> Result<(&str, usize)> {
    ensure!(cursor.len() <= 80, "Invalid search cursor");
    let (id, position) = cursor.split_once(':').context("Invalid search cursor")?;
    ensure!(!id.is_empty(), "Invalid search cursor");
    Ok((id, position.parse()?))
}

impl Sessions {
    pub fn close(&self, cursor: &str) -> Result<bool> {
        let (id, position) = parse_cursor(cursor)?;
        let mut store = self.store.lock().unwrap();
        let Some(snapshot) = store.entries.get(id) else {
            return Ok(false);
        };
        ensure!(
            position <= snapshot.state.lock().unwrap().positions.len(),
            "Invalid search cursor position"
        );
        snapshot.cancel.store(true, Ordering::Relaxed);
        snapshot.changed.notify_all();
        store.entries.remove(id);
        Ok(true)
    }

    pub fn start(&self, tool: &'static str, as_completed: bool) -> Result<Arc<Snapshot>> {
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
            as_completed,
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
        let (id, position) = parse_cursor(cursor)?;
        let snapshot = self
            .store
            .lock()
            .unwrap()
            .entries
            .get(id)
            .filter(|snapshot| snapshot.tool == tool)
            .cloned()
            .context("Search cursor expired or belongs to a different tool")?;
        snapshot.page(position, limit, cancel, Instant::now())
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

#[cfg(test)]
#[test]
fn expired_page_wait_returns_partial_and_empty_pages_with_resumable_cursors() {
    let snapshot = Snapshot {
        id: "test".into(),
        tool: "search_content",
        as_completed: false,
        state: Mutex::new(State {
            file: tempfile::tempfile().unwrap(),
            positions: Vec::new(),
            end: 0,
            revision: None,
            result: None,
            last_used: Instant::now(),
        }),
        changed: Condvar::new(),
        cancel: Arc::default(),
    };
    let request = AtomicBool::new(false);
    let elapsed = Instant::now() - PAGE_WAIT;
    let empty = snapshot.page(0, 2, &request, elapsed).unwrap();
    assert_eq!(empty["results"], json!([]));
    assert_eq!(empty["next_cursor"], "test:0");
    assert_eq!(empty["search_in_progress"], true);
    snapshot.set_revision(Revision {
        generation: "files-test.db".into(),
        revision: Some(1),
    });
    snapshot.push(&json!({"id": 1})).unwrap();
    let partial = snapshot.page(0, 2, &request, elapsed).unwrap();
    assert_eq!(partial["results"], json!([{"id": 1}]));
    assert_eq!(partial["next_cursor"], "test:1");
    let pending = snapshot.page(1, 2, &request, elapsed).unwrap();
    assert_eq!(pending["next_cursor"], partial["next_cursor"]);
    snapshot.push(&json!({"id": 2})).unwrap();
    snapshot.finish(Ok(SearchStats::default()));
    let last = snapshot.page(1, 2, &request, elapsed).unwrap();
    assert_eq!(last["results"], json!([{"id": 2}]));
    assert_eq!(last["next_cursor"], Value::Null);
    assert_eq!(last["search_in_progress"], false);
}

#[test]
fn closing_a_cursor_cancels_only_its_writer_and_releases_the_slot() {
    let sessions = Sessions::default();
    let first = sessions.start("search_content", true).unwrap();
    let other = sessions.start("search_files", false).unwrap();
    first.push(&json!({"id": 1})).unwrap();
    let page = first
        .page(0, 50, &AtomicBool::new(false), Instant::now())
        .unwrap();
    assert_eq!(page["search_in_progress"], true);
    assert!(page["next_offset"].is_null());
    let cursor = page["next_cursor"].as_str().unwrap();
    assert!(sessions.close(&format!("{}:2", first.id)).is_err());
    assert!(sessions.close(cursor).unwrap());
    assert!(!sessions.close(cursor).unwrap());
    assert!(first.cancel.load(Ordering::Relaxed));
    assert!(first.push(&json!({"id": 2})).is_err());
    assert!(!other.cancel.load(Ordering::Relaxed));
    assert_eq!(sessions.store.lock().unwrap().entries.len(), 1);
}
