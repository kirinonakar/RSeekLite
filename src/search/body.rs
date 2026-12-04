use super::page_path;
use crate::content::{Cancellation, Filter};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Rows};
use std::{
    collections::{HashMap, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Condvar, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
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
    answer: mpsc::Sender<Result<bool>>,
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

    fn next(&mut self) -> Result<Option<i64>> {
        if let Some(rows) = &mut self.rows {
            return Ok(rows.next()?.map(|row| row.get(0)).transpose()?);
        }
        let id = self
            .db
            .prepare_cached("SELECT id FROM temp.content_order WHERE seq=?")?
            .query_row([self.next_saved], |row| row.get(0))
            .optional()?;
        self.next_saved += i64::from(id.is_some());
        Ok(id)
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
    mut visit: impl FnMut(i64, Result<bool>) -> Result<bool>,
) -> Result<()> {
    let workers = *WORKERS;
    let finished = AtomicBool::new(false);
    let cancellation = Cancellation {
        request: cancel,
        finished: &finished,
    };
    let (send, jobs) = mpsc::channel::<Job>();
    let jobs = Mutex::new(jobs);
    let mut candidates = Candidates::new(db, rows)?;
    let detach_at = Instant::now() + SNAPSHOT_INTERVAL;
    let mut pending = VecDeque::with_capacity(workers * 2);
    let mut parents = HashMap::new();
    let mut enqueue = |candidates: &mut Candidates<'_>,
                       send: &mpsc::Sender<Job>,
                       pending: &mut VecDeque<_>|
     -> Result<()> {
        cancellation.check()?;
        if let Some(id) = candidates.next()? {
            if parents.len() >= 1024 {
                parents.clear();
            }
            let path = page_path(db, id, &mut parents)?;
            let (answer, result) = mpsc::channel();
            send.send(Job { path, answer })
                .context("Content search workers stopped")?;
            pending.push_back((id, result));
        }
        Ok(())
    };
    for _ in 0..workers * 2 {
        enqueue(&mut candidates, &send, &mut pending)?;
    }
    thread::scope(|scope| {
        for _ in 0..workers.min(pending.len()) {
            let mut scanner = filter.scanner();
            let (jobs, cancellation) = (&jobs, &cancellation);
            scope.spawn(move || {
                loop {
                    let job = jobs.lock().unwrap().recv();
                    let Ok(Job { path, answer }) = job else { break };
                    let result =
                        ScanSlot::acquire(cancellation).and_then(|_slot| {
                            match catch_unwind(AssertUnwindSafe(|| {
                                scanner.matches(&path, exclude_hidden, cancellation)
                            })) {
                                Ok(result) => result,
                                Err(_) => {
                                    scanner = filter.scanner();
                                    anyhow::bail!("File parser failed unexpectedly");
                                }
                            }
                        });
                    let _ = answer.send(result);
                }
            });
        }
        let result = (|| {
            // Waiting in candidate order preserves sort, result limits, and skipped-file counts.
            while let Some((id, answer)) = pending.pop_front() {
                let result = if candidates.rows.is_none() {
                    answer.recv().context("Content search worker stopped")?
                } else {
                    let remaining = detach_at.saturating_duration_since(Instant::now());
                    let ready = if remaining.is_zero() {
                        Err(mpsc::RecvTimeoutError::Timeout)
                    } else {
                        answer.recv_timeout(remaining)
                    };
                    match ready {
                        Ok(result) => result,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let queued =
                                std::iter::once(id).chain(pending.iter().map(|(id, _)| *id));
                            candidates.detach(Some(queued), &cancellation)?;
                            answer.recv().context("Content search worker stopped")?
                        }
                        Err(e) => return Err(e).context("Content search worker stopped"),
                    }
                };
                let matched = matches!(&result, Ok(true));
                let more = visit(id, result)?;
                if matched {
                    candidates.keep_result(id)?;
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
        .prepare("SELECT id FROM files WHERE parent=? ORDER BY id")
        .unwrap();
    let mut candidates = Candidates::new(&reader, stmt.query([root]).unwrap()).unwrap();
    assert_eq!(candidates.next().unwrap(), Some(ids[0]));
    assert_eq!(candidates.next().unwrap(), Some(ids[1]));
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
    let cancel = Cancellation {
        request: &stop,
        finished: &stop,
    };
    candidates
        .detach(Some(std::iter::once(ids[1])), &cancel)
        .unwrap();
    assert_eq!(candidates.next().unwrap(), Some(ids[2]));
    assert_eq!(candidates.next().unwrap(), None);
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
