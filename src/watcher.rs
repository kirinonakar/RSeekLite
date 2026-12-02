use crate::{
    config::{self, Config},
    index, ntfs,
};
use anyhow::{Context, Result};
use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{ModifyKind, RenameMode},
};
use rusqlite::{Connection, params};
use std::{
    collections::HashSet,
    fs, io,
    os::windows::fs::MetadataExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};

pub fn status(msg: &str) {
    if let Ok(home) = config::home() {
        let _ = fs::create_dir_all(&home);
        let _ = config::atomic_write(&home.join("engine.txt"), msg.as_bytes());
    }
}
pub fn refresh(db: &Connection, c: &Config, p: &Path) -> Result<()> {
    if index::excluded(c, p) || !c.targets.iter().any(|r| index::within(p, r)) {
        return Ok(());
    }
    let old = index::find(db, c, p)?;
    let m = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                || e.kind() == io::ErrorKind::PermissionDenied =>
        {
            if let Some(id) = old {
                index::remove(db, id)?
            }
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    let is_root = c.targets.iter().any(|r| r == p);
    let parent = if is_root {
        0
    } else {
        let Some(dir) = p.parent() else { return Ok(()) };
        if index::find(db, c, dir)?.is_none() {
            refresh(db, c, dir)?;
            return Ok(());
        }
        index::find(db, c, dir)?.unwrap()
    };
    if let Some(id) = old {
        let old_dir: bool =
            db.query_row("SELECT (attr & 16)!=0 FROM files WHERE id=?", [id], |r| {
                r.get(0)
            })?;
        if old_dir != m.is_dir() {
            index::remove(db, id)?;
            index::walk(db, c, p, parent, &mut |_| {})?;
            return Ok(());
        }
    } else if m.is_dir() {
        index::walk(db, c, p, parent, &mut |_| {})?;
        return Ok(());
    }
    let name = if is_root {
        p.as_os_str()
    } else {
        p.file_name().context("Missing name")?
    };
    index::entry(db, c, p, parent, name, &m)?;
    Ok(())
}
fn reconcile(db: &Connection, c: &Config, p: &Path) -> Result<()> {
    // Disk-backed marks bound memory even for a single extremely wide directory.
    let Some(parent) = index::find(db, c, p)? else {
        return refresh(db, c, p);
    };
    let entries = match fs::read_dir(p) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            db.execute("DELETE FROM seen", [])?;
            purge_children(db, parent)?;
            return Ok(());
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            index::remove(db, parent)?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    db.execute("DELETE FROM seen", [])?;
    let mut complete = true;
    for item in entries {
        let Ok(e) = item else {
            complete = false;
            continue;
        };
        let child = e.path();
        if index::excluded(c, &child) {
            continue;
        }
        let Ok(m) = e.metadata() else {
            complete = false;
            continue;
        };
        let id = index::entry(db, c, &child, parent, &e.file_name(), &m)?;
        db.execute("INSERT OR IGNORE INTO seen VALUES(?)", [id])?;
        if m.is_dir() && m.file_attributes() & 1024 == 0 {
            db.execute("INSERT INTO pending VALUES(?)", [id])?;
        }
    }
    if complete {
        purge_children(db, parent)?
    }
    Ok(())
}
fn purge_children(db: &Connection, parent: i64) -> Result<()> {
    db.execute("WITH RECURSIVE gone(id) AS (SELECT id FROM files WHERE parent=? AND id NOT IN seen UNION SELECT f.id FROM files f JOIN gone g ON f.parent=g.id) DELETE FROM files WHERE id IN gone",[parent])?;
    Ok(())
}
fn offline(c: &Config) -> Result<()> {
    let _lock = index::lock(c)?;
    let mut db = index::writer(c)?;
    db.execute_batch("CREATE TEMP TABLE pending(id INTEGER PRIMARY KEY);CREATE TEMP TABLE seen(id INTEGER PRIMARY KEY)")?;
    for root in &c.targets {
        check_stop()?;
        if !root.is_dir() {
            if let Some(id) = index::find(&db, c, root)? {
                let tx = db.transaction()?;
                index::remove(&tx, id)?;
                tx.commit()?;
            }
            continue;
        }
        let tx = db.transaction()?;
        match ntfs::catch_up(&tx, c, root) {
            Ok(true) => {
                tx.commit()?;
                continue;
            }
            Ok(false) => {}
            Err(_) => {
                if let Some(id) = index::find(&tx, c, root)? {
                    index::remove(&tx, id)?;
                }
                tx.execute_batch("SAVEPOINT recover_volume")?;
                if ntfs::build(&tx, c, root).ok().flatten().is_some() {
                    tx.execute_batch("RELEASE recover_volume")?;
                    tx.commit()?;
                    continue;
                }
                tx.execute_batch("ROLLBACK TO recover_volume; RELEASE recover_volume")?;
            }
        }
        reconcile(&tx, c, root)?;
        tx.commit()?;
        loop {
            check_stop()?;
            let ids = db
                .prepare("SELECT id FROM pending LIMIT 64")?
                .query_map([], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if ids.is_empty() {
                break;
            }
            let tx = db.transaction()?;
            for id in ids {
                tx.execute("DELETE FROM pending WHERE id=?", [id])?;
                let p = index::path(&tx, id)?;
                reconcile(&tx, c, &p)?;
            }
            tx.commit()?;
        }
    }
    Ok(())
}
fn ready(c: &Config) -> bool {
    index::reader(c)
        .and_then(|db| {
            let s: String =
                db.query_row("SELECT value FROM meta WHERE key='signature'", [], |r| {
                    r.get(0)
                })?;
            let check: String = db.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
            Ok(check == "ok" && s == index::signature(c)?)
        })
        .unwrap_or(false)
}
pub enum Msg {
    Change(Event),
    Rescan,
    Rebuild,
    Reload,
    Stop,
}
thread_local! {static STOP:std::cell::RefCell<Option<Arc<AtomicBool>>>=const{std::cell::RefCell::new(None)};}
pub fn stopping() -> bool {
    STOP.with(|v| {
        v.borrow()
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Acquire))
    })
}
pub fn check_stop() -> Result<()> {
    anyhow::ensure!(!stopping(), "Indexing cancelled");
    Ok(())
}
pub struct Engine {
    pub stop: Arc<AtomicBool>,
    pub tx: SyncSender<Msg>,
    pub join: std::thread::JoinHandle<()>,
}
pub fn start() -> Engine {
    let (tx, rx) = mpsc::sync_channel(4096);
    let send = tx.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let join = std::thread::spawn(move || {
        STOP.with(|slot| *slot.borrow_mut() = Some(flag));
        while !stopping() {
            match session(&rx, &send) {
                Ok(false) => break,
                Ok(true) => continue,
                Err(e) => {
                    if stopping() {
                        break;
                    }
                    status(&format!("Error: {e:#}"));
                    match rx.recv_timeout(Duration::from_secs(60)) {
                        Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                        _ => continue,
                    }
                }
            }
        }
    });
    Engine { tx, join, stop }
}
fn session(rx: &Receiver<Msg>, tx: &SyncSender<Msg>) -> Result<bool> {
    let c = Config::load()?;
    let overflow = Arc::new(AtomicBool::new(false));
    let flag = overflow.clone();
    let send = tx.clone();
    let exclusions = c.clone();
    let mut w = RecommendedWatcher::new(
        move |result: notify::Result<Event>| {
            if result.as_ref().is_ok_and(|e| {
                !e.need_rescan()
                    && !e.paths.is_empty()
                    && e.paths.iter().all(|p| index::excluded(&exclusions, p))
            }) {
                return;
            }
            let msg = match result {
                Ok(e) if !e.need_rescan() => Msg::Change(e),
                _ => Msg::Rescan,
            };
            if send.try_send(msg).is_err() {
                flag.store(true, Ordering::Release);
            }
        },
        notify::Config::default(),
    )?;
    let mut fallback = false;
    for p in &c.targets {
        if w.watch(p, RecursiveMode::Recursive).is_err() {
            fallback = true;
        }
    }
    if ready(&c) {
        status("Checking changes");
        if let Err(e) = offline(&c) {
            status(&format!("Recovering: {e}"));
            index::rebuild(&c, |n| status(&format!("Indexing {n}")))?;
        }
    } else {
        status("Indexing");
        index::rebuild(&c, |n| status(&format!("Indexing {n}")))?;
    }
    status("Ready");
    let mut next = Instant::now() + Duration::from_secs(300);
    loop {
        let first = if fallback {
            rx.recv_timeout(next.saturating_duration_since(Instant::now()))
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        let mut batch = vec![match first {
            Ok(m) => m,
            Err(RecvTimeoutError::Disconnected) => return Ok(false),
            Err(RecvTimeoutError::Timeout) => {
                next = Instant::now() + Duration::from_secs(300);
                Msg::Rescan
            }
        }];
        // Coalesce writes only after a change wakes the worker.
        if matches!(batch[0], Msg::Change(_)) {
            let end = Instant::now() + Duration::from_millis(90);
            while batch.len() < 2048 {
                match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                    Ok(m) => batch.push(m),
                    Err(_) => break,
                }
            }
        }
        if batch.iter().any(|m| matches!(m, Msg::Stop)) {
            return Ok(false);
        }
        if batch.iter().any(|m| matches!(m, Msg::Reload)) {
            return Ok(true);
        }
        if batch.iter().any(|m| matches!(m, Msg::Rebuild)) {
            status("Indexing");
            index::rebuild(&c, |n| status(&format!("Indexing {n}")))?;
            status("Ready");
            continue;
        }
        if overflow.swap(false, Ordering::AcqRel) || batch.iter().any(|m| matches!(m, Msg::Rescan))
        {
            offline(&c)?;
            status("Ready");
            continue;
        }
        let mut paths = HashSet::new();
        let mut moves = vec![];
        for msg in batch {
            if let Msg::Change(e) = msg {
                if matches!(e.kind, EventKind::Access(_)) {
                    continue;
                }
                if matches!(
                    e.kind,
                    EventKind::Modify(ModifyKind::Name(RenameMode::Both))
                ) && e.paths.len() == 2
                {
                    moves.push((e.paths[0].clone(), e.paths[1].clone()));
                }
                for p in e.paths {
                    if !index::excluded(&c, &p) {
                        paths.insert(p);
                    }
                }
            }
        }
        if paths.is_empty() {
            continue;
        }
        let _lock = index::lock(&c)?;
        let mut db = index::writer(&c)?;
        let txn = db.transaction()?;
        for root in &c.targets {
            if paths.iter().any(|p| index::within(p, root)) && ntfs::catch_up(&txn, &c, root)? {
                paths.retain(|p| !index::within(p, root));
                moves.retain(|(p, _)| !index::within(p, root));
            }
        }
        for (old, new) in moves {
            relocate(&txn, &c, &old, &new)?;
        }
        for p in paths {
            refresh(&txn, &c, &p)?;
        }
        txn.commit()?;
        status("Ready");
    }
}
fn relocate(db: &Connection, c: &Config, old: &Path, new: &Path) -> Result<()> {
    if index::excluded(c, new) {
        return Ok(());
    }
    if let (Some(id), Some(dir), Some(name)) =
        (index::find(db, c, old)?, new.parent(), new.file_name())
        && let Some(parent) = index::find(db, c, dir)?
        && index::find(db, c, new)?.is_none()
    {
        db.execute(
            "UPDATE files SET parent=?,raw=? WHERE id=?",
            params![parent, index::raw(name), id],
        )?;
    }
    Ok(())
}
