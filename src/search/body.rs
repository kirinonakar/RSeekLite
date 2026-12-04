use super::page_path;
use crate::content::{Cancellation, Filter};
use anyhow::{Context, Result};
use rusqlite::{Connection, Rows};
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
    time::Duration,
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

pub(super) fn stream(
    db: &Connection,
    rows: &mut Rows<'_>,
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
    let mut pending = VecDeque::with_capacity(workers * 2);
    let mut parents = HashMap::new();
    let mut enqueue = |send: &mpsc::Sender<Job>, pending: &mut VecDeque<_>| -> Result<()> {
        cancellation.check()?;
        if let Some(row) = rows.next()? {
            let id = row.get(0)?;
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
        enqueue(&send, &mut pending)?;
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
                if !visit(id, answer.recv().context("Content search worker stopped")?)? {
                    break;
                }
                enqueue(&send, &mut pending)?;
            }
            Ok(())
        })();
        finished.store(true, Ordering::Relaxed);
        drop(send);
        result
    })
}
