use super::{BodyOrder, cached_parent, path_with_parent};
use crate::content::{Cancellation, Filter, LineLimits, LineMatches};
use anyhow::{Context, Result};
use crossbeam_channel as channel;
use rusqlite::{Connection, Rows};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Condvar, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

static WORKERS: LazyLock<usize> = LazyLock::new(|| {
    thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4)
});
static SCAN_SLOTS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());
const JOBS_PER_SLOT: usize = 4;

struct ScanSlot;

impl ScanSlot {
    fn acquire(cancel: &Cancellation<'_>) -> Result<Self> {
        let (running, ready) = &SCAN_SLOTS;
        let mut running = running.lock().unwrap();
        loop {
            cancel.check()?;
            if *running < *WORKERS {
                *running += 1;
                return Ok(Self);
            }
            (running, _) = ready
                .wait_timeout(running, Duration::from_millis(25))
                .unwrap();
        }
    }
}

impl Drop for ScanSlot {
    fn drop(&mut self) {
        let (running, ready) = &SCAN_SLOTS;
        *running.lock().unwrap() -= 1;
        ready.notify_one();
    }
}

struct Job {
    path: PathBuf,
    sequence: i64,
}

struct Candidate {
    id: i64,
    parent: i64,
    name: OsString,
    attr: u32,
}

impl Candidate {
    fn from_row(row: &rusqlite::Row<'_>) -> Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            parent: row.get(1)?,
            name: crate::index::unpack(row.get_ref(2)?.as_blob()?)?,
            attr: row.get(3)?,
        })
    }
}

const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(1);

struct Candidates<'a> {
    db: &'a Connection,
    rows: Option<Rows<'a>>,
    next_saved: i64,
}

impl<'a> Candidates<'a> {
    fn new(db: &'a Connection, rows: Rows<'a>) -> Result<Self> {
        db.execute_batch(
            "CREATE TEMP TABLE content_order(seq INTEGER PRIMARY KEY, id INTEGER NOT NULL);",
        )?;
        Ok(Self {
            db,
            rows: Some(rows),
            next_saved: 1,
        })
    }

    fn next(&mut self) -> Result<Option<Candidate>> {
        if let Some(rows) = &mut self.rows {
            return rows.next()?.map(Candidate::from_row).transpose();
        }
        let mut stmt = self.db.prepare_cached(
            "SELECT f.id,f.parent,f.raw,f.attr FROM temp.content_order r
             CROSS JOIN temp.content_files f ON f.id=r.id WHERE r.seq=?",
        )?;
        let mut rows = stmt.query([self.next_saved])?;
        let candidate = rows.next()?.map(Candidate::from_row).transpose()?;
        self.next_saved += i64::from(candidate.is_some());
        Ok(candidate)
    }

    fn keep_result(&self, id: i64) -> Result<()> {
        if self.rows.is_some() {
            self.db
                .prepare_cached("INSERT INTO temp.content_order(id) VALUES(?)")?
                .execute([id])?;
        }
        Ok(())
    }

    fn detach(
        &mut self,
        queued: Option<impl Iterator<Item = i64>>,
        cancel: &Cancellation<'_>,
    ) -> Result<()> {
        let Some(mut rows) = self.rows.take() else {
            return Ok(());
        };
        if let Some(queued) = queued {
            let mut save = self
                .db
                .prepare_cached("INSERT INTO temp.content_order(id) VALUES(?)")?;
            for id in queued {
                save.execute([id])?;
            }
            // The first rows are matches already emitted or candidates already
            // queued. Continue feeding workers from the next unseen candidate.
            self.next_saved = self.db.last_insert_rowid() + 1;
            while let Some(row) = rows.next()? {
                cancel.check()?;
                save.execute([row.get::<_, i64>(0)?])?;
            }
        }
        drop(rows);
        cancel.check()?;
        self.db.execute_batch(
            "CREATE TEMP TABLE content_files(
                id INTEGER PRIMARY KEY, parent INTEGER NOT NULL, raw BLOB NOT NULL,
                name TEXT NOT NULL, fold TEXT NOT NULL, attr INTEGER NOT NULL, size INTEGER, mtime INTEGER
             );
             INSERT INTO temp.content_files
             SELECT f.id,f.parent,n.raw,f.name,f.fold,f.attr,f.size,f.mtime
             FROM temp.content_order r CROSS JOIN main.files f ON f.id=r.id
             CROSS JOIN lookup_names n ON n.id=f.id;
             WITH RECURSIVE parents(id) AS (
                SELECT DISTINCT parent FROM temp.content_files WHERE parent!=0
                UNION
                SELECT f.parent FROM parents p CROSS JOIN main.files f ON f.id=p.id WHERE f.parent!=0
             )
             INSERT OR IGNORE INTO temp.content_files
             SELECT f.id,f.parent,n.raw,f.name,f.fold,f.attr,f.size,f.mtime
             FROM parents p CROSS JOIN main.files f ON f.id=p.id CROSS JOIN lookup_names n ON n.id=f.id;
             DROP VIEW IF EXISTS temp.lookup_names;
             CREATE TEMP VIEW lookup_names AS SELECT id,parent,raw FROM temp.content_files;
             CREATE TEMP VIEW files AS SELECT * FROM temp.content_files;
             COMMIT;",
        )?;
        Ok(())
    }
}

pub(super) fn stream(
    db: &Connection,
    rows: Rows<'_>,
    filter: &Filter,
    exclude_hidden: bool,
    cancel: &AtomicBool,
    order: BodyOrder,
    lines: Option<LineLimits>,
    accept_path: &mut dyn FnMut(&std::path::Path, u32) -> bool,
    mut visit: impl FnMut(Option<(i64, Result<Option<LineMatches>>)>) -> Result<bool>,
) -> Result<()> {
    let workers = *WORKERS;
    let finished = AtomicBool::new(false);
    let cancellation = Cancellation::new(cancel, &finished);
    let in_flight = workers * 3;
    let (send, jobs) = channel::bounded::<Job>(in_flight);
    let (answer, results) = channel::bounded(in_flight);
    let mut candidates = Candidates::new(db, rows)?;
    if order == BodyOrder::Preview {
        db.execute_batch(
            "CREATE TEMP TABLE content_matches(seq INTEGER PRIMARY KEY, id INTEGER NOT NULL);",
        )?;
    }
    let detach_at = Instant::now() + SNAPSHOT_INTERVAL;
    let mut pending = BTreeMap::new();
    let mut parents = HashMap::new();
    let mut sequence = 0;
    let mut enqueue = |candidates: &mut Candidates<'_>,
                       send: &channel::Sender<Job>,
                       pending: &mut BTreeMap<i64, i64>|
     -> Result<()> {
        cancellation.check()?;
        while let Some(Candidate {
            id,
            parent,
            name,
            attr,
        }) = candidates.next()?
        {
            cancellation.check()?;
            if parents.len() >= 1024 {
                parents.clear();
            }
            let path = path_with_parent(parent, name, |parent| {
                cached_parent(db, &mut parents, parent)
            })?;
            if !accept_path(&path, attr) {
                continue;
            }
            sequence += 1;
            send.send(Job { path, sequence })
                .context("Content search workers stopped")?;
            pending.insert(sequence, id);
            break;
        }
        Ok(())
    };
    for _ in 0..in_flight {
        enqueue(&mut candidates, &send, &mut pending)?;
    }
    thread::scope(|scope| {
        for _ in 0..workers.min(pending.len()) {
            let mut scanner = filter.scanner();
            let (jobs, cancellation) = (&jobs, &cancellation);
            let answer = answer.clone();
            scope.spawn(move || {
                while let Ok(first) = jobs.recv() {
                    let Ok(_slot) = ScanSlot::acquire(cancellation) else {
                        break;
                    };
                    // Share one slot across queued files and release it before waiting for more.
                    for Job { path, sequence } in
                        std::iter::once(first).chain(jobs.try_iter().take(JOBS_PER_SLOT - 1))
                    {
                        if cancellation.check().is_err() {
                            return;
                        }
                        let result = match catch_unwind(AssertUnwindSafe(|| {
                            if let Some(limits) = lines {
                                let lines = scanner.matching_lines(
                                    &path,
                                    exclude_hidden,
                                    cancellation,
                                    limits,
                                    &[],
                                )?;
                                Ok((lines.count > 0).then_some(lines))
                            } else {
                                Ok(scanner
                                    .matches(&path, exclude_hidden, cancellation)?
                                    .then(LineMatches::default))
                            }
                        })) {
                            Ok(result) => result,
                            Err(_) => {
                                scanner = filter.scanner();
                                Err(anyhow::anyhow!("File parser failed unexpectedly"))
                            }
                        };
                        if answer.send((sequence, result)).is_err() {
                            return;
                        }
                    }
                }
            });
        }
        drop(answer);
        let result = (|| {
            let mut buffered = BTreeMap::new();
            while let Some((&first, _)) = pending.first_key_value() {
                cancellation.check()?;
                if candidates.rows.is_some() && Instant::now() >= detach_at {
                    candidates.detach(Some(pending.values().copied()), &cancellation)?;
                }
                let (sequence, result) = if let Some(result) = buffered.remove(&first) {
                    (first, result)
                } else {
                    match results.recv_timeout(Duration::from_millis(20)) {
                        Ok(result) => result,
                        Err(channel::RecvTimeoutError::Timeout) => {
                            if order == BodyOrder::Preview {
                                visit(None)?;
                            }
                            continue;
                        }
                        Err(error) => return Err(error).context("Content search workers stopped"),
                    }
                };
                if order == BodyOrder::Sorted && sequence != first {
                    buffered.insert(sequence, result);
                    continue;
                }
                let id = pending
                    .remove(&sequence)
                    .context("Unexpected parser result")?;
                let matched = matches!(&result, Ok(Some(_)));
                let more = visit(Some((id, result)))?;
                if matched {
                    candidates.keep_result(id)?;
                    if order == BodyOrder::Preview {
                        db.prepare_cached("INSERT INTO temp.content_matches VALUES(?,?)")?
                            .execute((sequence, id))?;
                    }
                }
                if !more {
                    break;
                }
                enqueue(&mut candidates, &send, &mut pending)?;
            }
            candidates.detach(None::<std::iter::Empty<i64>>, &cancellation)?;
            Ok(())
        })();
        finished.store(true, Ordering::Relaxed);
        drop(send);
        result
    })
}

pub(crate) fn preview(
    path: &std::path::Path,
    filters: &[Filter],
    limits: LineLimits,
    stop: &AtomicBool,
) -> Result<LineMatches> {
    let cancel = Cancellation::new(stop, stop);
    let _slot = ScanSlot::acquire(&cancel)?;
    let (filter, alternatives) = filters.split_first().context("Missing content filter")?;
    filter
        .scanner()
        .matching_lines(path, false, &cancel, limits, alternatives)
}

#[cfg(test)]
#[test]
fn detached_content_results_keep_their_paths_and_allow_wal_checkpointing() {
    use crate::{index, search};
    use rusqlite::OpenFlags;
    use std::{ffi::OsStr, path::Path};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("index.db");
    let writer = Connection::open(&path).unwrap();
    index::schema(&writer).unwrap();
    index::finish(&writer, false).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0")
        .unwrap();
    writer.busy_timeout(Duration::ZERO).unwrap();
    let root = index::put(&writer, 0, OsStr::new(r"C:\project"), 16, None, None, None).unwrap();
    let ids = ["first.txt", "queued.txt", "unread.txt"]
        .map(|name| index::put(&writer, root, OsStr::new(name), 0, None, None, None).unwrap());
    let checkpoint = || {
        writer
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(checkpoint(), 0);
    let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    reader
        .execute_batch("PRAGMA temp_store=FILE; BEGIN")
        .unwrap();
    let mut stmt = reader
        .prepare("SELECT id,parent,raw,attr FROM files WHERE parent=? ORDER BY id")
        .unwrap();
    let mut candidates = Candidates::new(&reader, stmt.query([root]).unwrap()).unwrap();
    assert_eq!(
        candidates.next().unwrap().map(|entry| entry.id),
        Some(ids[0])
    );
    assert_eq!(
        candidates.next().unwrap().map(|entry| entry.id),
        Some(ids[1])
    );
    let mut parents = HashMap::new();
    assert_eq!(
        search::page_hit(&reader, ids[0], &mut parents)
            .unwrap()
            .path,
        Path::new(r"C:\project\first.txt")
    );
    candidates.keep_result(ids[0]).unwrap();

    index::relocate(&writer, root, 0, OsStr::new(r"C:\renamed")).unwrap();
    assert_eq!(checkpoint(), 1);
    let stop = AtomicBool::new(false);
    let cancel = Cancellation::new(&stop, &stop);
    candidates
        .detach(Some(std::iter::once(ids[1])), &cancel)
        .unwrap();
    let resumed = candidates.next().unwrap().unwrap();
    assert_eq!(resumed.id, ids[2]);
    assert_eq!(resumed.parent, root);
    assert_eq!(resumed.name, "unread.txt");
    assert!(candidates.next().unwrap().is_none());
    assert!(reader.is_autocommit());
    assert_eq!(checkpoint(), 0);
    assert_eq!(
        index::path(&writer, ids[2]).unwrap(),
        Path::new(r"C:\renamed\unread.txt")
    );
    parents.clear();
    assert_eq!(
        search::page_hit(&reader, ids[2], &mut parents)
            .unwrap()
            .path,
        Path::new(r"C:\project\unread.txt")
    );
    assert_eq!(
        search::hit(&reader, ids[1]).unwrap().path,
        Path::new(r"C:\project\queued.txt")
    );

    reader
        .execute_batch("CREATE TEMP TABLE result_ids AS SELECT id FROM temp.content_order;")
        .unwrap();
    let mut sorted = Vec::new();
    search::order_results(&reader, "path", true, |id| {
        sorted.push(id);
        Ok(())
    })
    .unwrap();
    assert_eq!(sorted, [ids[2], ids[1], ids[0]]);
}
