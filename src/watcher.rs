use crate::{
    config::{self, Config},
    index, ntfs,
};
use anyhow::{Context, Result};
use notify::{
    Event, EventKind, RecommendedWatcher, RecursiveMode, WatchPathConfig, Watcher,
    event::{ModifyKind, RenameMode},
};
use rusqlite::{Connection, OptionalExtension};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};

pub fn status(msg: &str) {
    if let Ok(home) = config::home() {
        let _ = fs::create_dir_all(&home);
        let file = home.join("engine.txt");
        if !fs::read(&file).is_ok_and(|v| v == msg.as_bytes()) {
            let _ = config::atomic_write(&file, msg.as_bytes());
        }
    }
}
pub fn index_changed() {
    if let Ok(home) = config::home()
        && let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
    {
        let _ = config::atomic_write(
            &home.join("index-update.txt"),
            now.as_nanos().to_string().as_bytes(),
        );
    }
}

pub(crate) fn last_updated(home: &Path, database: &Path) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(stamp) = fs::read_to_string(home.join("index-update.txt"))
        && let Ok(nanos) = stamp.trim().parse::<u64>()
        && let Some(time) = chrono::DateTime::from_timestamp(
            (nanos / 1_000_000_000) as i64,
            (nanos % 1_000_000_000) as u32,
        )
    {
        return Some(time);
    }
    // Older profiles may have a usable database without the update marker.
    Some(fs::metadata(database).ok()?.modified().ok()?.into())
}
pub fn refresh(db: &Connection, c: &Config, p: &Path) -> Result<()> {
    refresh_with_hints(db, c, p, &mut [])
}

fn refresh_with_hints(db: &Connection, c: &Config, p: &Path, hints: &mut [i64]) -> Result<()> {
    if index::excluded(c, p) || !c.targets.iter().any(|r| index::within(p, r)) {
        return Ok(());
    }
    let is_root = c.targets.iter().any(|r| r == p);
    let location = index::locate(db, c, p, hints)?;
    let old = location.and_then(|(_, id)| id);
    let m = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if is_root && e.kind() == io::ErrorKind::PermissionDenied => return Ok(()),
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
    if index::excluded_entry(c, p, m.file_attributes()) {
        if let Some(id) = old {
            index::remove(db, id)?;
        }
        return Ok(());
    }
    let Some((parent, _)) = location else {
        return refresh_with_hints(db, c, p.parent().context("Missing parent")?, hints);
    };
    if let Some(id) = old {
        let (attr, size, mt, ct) = index::file_metadata(c, &m);
        let old_attr: u32 = db
            .prepare_cached("SELECT attr FROM files WHERE id=?")?
            .query_row([id], |row| row.get(0))?;
        if (old_attr ^ attr) & (16 | 1024) != 0 {
            index::remove(db, id)?;
            index::walk(db, c, p, parent, &mut |_| {})?;
        } else {
            index::update_metadata(db, id, attr, size, mt, ct)?;
        }
        return Ok(());
    } else if m.is_dir() {
        index::walk(db, c, p, parent, &mut |_| {})?;
        return Ok(());
    }
    let name = if is_root {
        p.as_os_str()
    } else {
        p.file_name().context("Missing name")?
    };
    index::metadata_entry(db, c, parent, name, &m)?;
    Ok(())
}
type IndexedEntry = (i64, u32, Option<i64>, Option<i64>, Option<i64>);

fn reconcile(db: &Connection, c: &Config, p: &Path, parent: i64) -> Result<()> {
    let mut entries = match index::Directory::open(p) {
        Ok(v) => v,
        Err(e)
            if e.kind() == io::ErrorKind::PermissionDenied && !c.targets.iter().any(|r| r == p) =>
        {
            db.execute(
                "WITH RECURSIVE gone(id) AS (
                    SELECT id FROM files WHERE parent=?1
                    UNION SELECT f.id FROM files f JOIN gone g ON f.parent=g.id
                 ) DELETE FROM files WHERE id IN gone",
                [parent],
            )?;
            return Ok(());
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            index::remove(db, parent)?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    // Typical directories fit in one bounded page. Compare in memory so an unchanged
    // tree does not execute two writes and a name lookup for every file at startup.
    let mut stmt = db.prepare_cached(
        "SELECT raw,id,attr,size,mtime,ctime FROM files WHERE parent=? LIMIT 2049",
    )?;
    let mut known = HashMap::new();
    let mut rows = stmt.query([parent])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        known.insert(
            row.get::<_, Vec<u8>>(0)?,
            (
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ),
        );
        count += 1;
    }
    drop(rows);
    let small = count <= 2048;
    if !small {
        known.clear();
        // Key just this directory's children by their stored names. The temp
        // table spills to disk and leaves compact indexes unchanged.
        db.execute("DELETE FROM reconcile_children", [])?;
        db.execute(
            "INSERT INTO reconcile_children SELECT raw,id FROM files WHERE parent=?",
            [parent],
        )?;
    }
    let mut take = db.prepare_cached(
        "DELETE FROM reconcile_children WHERE (raw,id)=(
            SELECT raw,id FROM reconcile_children WHERE raw=?1 ORDER BY id LIMIT 1
         ) RETURNING id",
    )?;
    let mut metadata =
        db.prepare_cached("SELECT id,attr,size,mtime,ctime FROM files WHERE id=?")?;
    loop {
        check_stop()?;
        let item = match entries.next_entry() {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(_) => return Ok(()), // Preserve unobserved entries after a partial listing.
        };
        let child = p.join(&item.name);
        if index::excluded(c, &child) || index::excluded_entry(c, &child, item.attr) {
            continue;
        }
        let name = item.name;
        let is_dir = item.attr & 16 != 0;
        let raw = index::packed(&name);
        let old: Option<IndexedEntry> = if small {
            known.remove(raw.as_ref())
        } else if let Some(id) = take
            .query_row([raw.as_ref()], |row| row.get::<_, i64>(0))
            .optional()?
        {
            Some(metadata.query_row([id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?)
        } else {
            None
        };
        let attr = if c.attributes {
            item.attr
        } else {
            item.attr & (16 | 1024)
        };
        let size = (c.sizes && !is_dir).then_some(item.size);
        let mt = c.modified.then_some(item.modified);
        let ct = Some(item.created);
        let id = match old {
            Some((id, a, sz, modified, created))
                if (a, sz, modified, created) == (attr, size, mt, ct) =>
            {
                id
            }
            Some((id, a, ..)) if (a ^ attr) & (16 | 1024) != 0 => {
                index::remove(db, id)?;
                index::put(db, parent, &name, attr, size, mt, ct)?
            }
            Some((id, ..)) => {
                index::update_metadata(db, id, attr, size, mt, ct)?;
                id
            }
            None => index::put(db, parent, &name, attr, size, mt, ct)?,
        };
        if is_dir && item.attr & 1024 == 0 {
            db.execute("INSERT OR IGNORE INTO pending VALUES(?)", [id])?;
        }
    }
    if small {
        for (id, ..) in known.into_values() {
            index::remove(db, id)?;
        }
    } else {
        db.execute_batch(
            "WITH RECURSIVE gone(id) AS (
                SELECT id FROM reconcile_children
                UNION SELECT f.id FROM files f JOIN gone g ON f.parent=g.id
             ) DELETE FROM files WHERE id IN gone;
             DELETE FROM reconcile_children;",
        )?;
    }
    Ok(())
}
#[derive(Default)]
struct Pending {
    paths: HashSet<PathBuf>,
    moves: Vec<(PathBuf, PathBuf)>,
    rescan: HashSet<PathBuf>,
    retries: HashMap<PathBuf, (Instant, usize)>,
}

const REFRESH_PERIOD: Duration = Duration::from_secs(300);
const WRITER_IDLE: Duration = Duration::from_secs(2);
const RETRY_SECONDS: [u64; 3] = [1, 5, 30];
const MAX_PATHS: usize = 32768;

impl Pending {
    fn has_events(&self) -> bool {
        !self.rescan.is_empty() || !self.paths.is_empty() || !self.moves.is_empty()
    }

    fn next_wake(&self, periodic: Option<Instant>) -> Option<Instant> {
        if self.has_events() {
            return Some(Instant::now());
        }
        self.retries
            .values()
            .map(|&(at, _)| at)
            .chain(periodic)
            .min()
    }

    fn take_paths(&mut self, now: Instant) -> HashSet<PathBuf> {
        let mut paths = std::mem::take(&mut self.paths);
        for (path, &(at, _)) in &self.retries {
            if at <= now {
                paths.insert(path.clone());
            }
        }
        paths
    }

    fn retry(&mut self, path: PathBuf, now: Instant, targets: &[PathBuf]) {
        let attempt = self.retries.remove(&path).map_or(0, |(_, n)| n);
        if let Some(&seconds) = RETRY_SECONDS.get(attempt) {
            if self.retries.len() < MAX_PATHS {
                self.retries
                    .insert(path, (now + Duration::from_secs(seconds), attempt + 1));
            } else {
                queue_rescan(self, targets, None, &[path]);
            }
        }
    }
}

fn periodic_due(next: Option<Instant>, now: Instant) -> bool {
    next.is_some_and(|at| now >= at)
}

fn register_watches(
    targets: &[PathBuf],
    can_watch: impl Fn(&Path) -> bool,
    mut watch: impl FnMut(&Path, u64) -> bool,
) -> Vec<PathBuf> {
    let mut periodic = Vec::new();
    for (id, root) in targets.iter().enumerate() {
        // A recursive watch holds a directory handle until the session ends.
        // Keep IDs relative to all targets so overflow events still map correctly.
        if !can_watch(root) || !watch(root, id as u64) {
            periodic.push(root.clone());
        }
    }
    periodic
}

#[cfg(test)]
#[test]
fn usb_roots_skip_registration_and_keep_other_watch_ids_stable() {
    let targets = [r"E:\", r"F:\photos", r"C:\", r"D:\"].map(PathBuf::from);
    let mut registered = Vec::new();
    let periodic = register_watches(
        &targets,
        |p| p != targets[0] && p != targets[1],
        |p, id| {
            registered.push((p.to_owned(), id));
            p == targets[2]
        },
    );
    assert_eq!(
        registered,
        [(targets[2].clone(), 2), (targets[3].clone(), 3)]
    );
    assert_eq!(
        periodic,
        [targets[0].clone(), targets[1].clone(), targets[3].clone()]
    );
}

#[cfg(test)]
#[test]
fn periodic_scan_refreshes_files_and_releases_the_directory() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("removable");
    fs::create_dir(&root).unwrap();
    let c = Config {
        targets: vec![root.clone()],
        index_dir: Some(dir.path().join("index")),
        ..Config::default()
    };
    let periodic = register_watches(&c.targets, |_| false, |_, _| panic!("unexpected watch"));
    index::rebuild(&c, ntfs::ScanMethod::Directory, |_| {}).unwrap();
    let added = root.join("new.txt");
    fs::write(&added, b"new").unwrap();
    assert!(automatic_offline(&c, &periodic, &Mutex::default()).unwrap());
    let db = index::reader(&c).unwrap();
    assert!(index::find(&db, &c, &added).unwrap().is_some());
    // An outstanding ReadDirectoryChangesW handle would prevent exclusive access.
    fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&root)
        .unwrap();
}

fn queue_rescan(pending: &mut Pending, targets: &[PathBuf], watch_id: Option<u64>, paths: &[PathBuf]) {
    // Windows overflow events have no paths, but carry the watch registration's ID.
    if let Some(root) = watch_id.and_then(|id| targets.get(id as usize)) {
        pending.rescan.insert(root.clone());
        return;
    }
    pending.rescan.extend(
        targets
            .iter()
            .filter(|root| paths.is_empty() || paths.iter().any(|path| index::within(path, root)))
            .cloned(),
    );
}

fn apply_changes(
    db: &mut Connection,
    c: &Config,
    paths: HashSet<PathBuf>,
    moves: Vec<(PathBuf, PathBuf)>,
    pending: &Mutex<Pending>,
    hints: &mut [i64],
) -> Result<bool> {
    let before = db.total_changes();
    let mut tx = db.transaction()?;
    for (old, new) in moves {
        relocate(&tx, c, &old, &new)?;
    }
    let mut changed = tx.total_changes() != before;
    let mut retry = Vec::new();
    let mut refresh_path = |path: &Path| -> Result<Option<io::Error>> {
        let before = tx.total_changes();
        let mut savepoint = tx.savepoint()?;
        match refresh_with_hints(&savepoint, c, path, hints) {
            Ok(()) => {
                savepoint.commit()?;
                changed |= tx.total_changes() != before;
                Ok(None)
            }
            Err(e) => match e.downcast::<io::Error>() {
                Ok(e) => {
                    savepoint.rollback()?;
                    savepoint.commit()?;
                    Ok(Some(e))
                }
                Err(e) => Err(e),
            },
        }
    };
    for path in &paths {
        if refresh_path(path)?.is_some() {
            retry.push(path);
        }
    }
    let mut failed = HashSet::new();
    let mut message = None;
    for path in retry {
        if let Some(e) = refresh_path(path)? {
            message = Some(format!("Could not refresh {}: {e}", path.display()));
            failed.insert(path.clone());
        }
    }
    tx.commit()?;
    let mut batch = pending.lock().unwrap();
    let before_retries = batch.retries.len();
    if before_retries != 0 {
        batch
            .retries
            .retain(|p, _| !paths.contains(p) || failed.contains(p));
    }
    let now = Instant::now();
    for path in failed {
        batch.retry(path, now, &c.targets);
    }
    let recovered = before_retries != 0 && batch.retries.is_empty();
    drop(batch);
    if let Some(message) = message {
        status(&message);
    } else if changed || recovered {
        status("Ready");
    }
    Ok(changed)
}

fn flush_changes(db: &mut Connection, c: &Config, pending: &Mutex<Pending>) -> Result<()> {
    let (paths, moves) = {
        let mut batch = pending.lock().unwrap();
        (
            batch.take_paths(Instant::now()),
            std::mem::take(&mut batch.moves),
        )
    };
    if !paths.is_empty() {
        // Finish the live batch we just took. A drive event may interrupt
        // background reconciliation, but must not discard pending file changes.
        let pause = BACKGROUND_PAUSE.take();
        let changed = apply_changes(db, c, paths, moves, pending, &mut []);
        BACKGROUND_PAUSE.set(pause);
        if changed? {
            index_changed();
        }
    }
    Ok(())
}

fn offline(c: &Config, roots: &[PathBuf], pending: &Mutex<Pending>) -> Result<bool> {
    scan_changes(c, roots, pending, None)
}

fn scan_changes(
    c: &Config,
    roots: &[PathBuf],
    pending: &Mutex<Pending>,
    publish: Option<fn()>,
) -> Result<bool> {
    let _lock = index::lock(c)?;
    let mut db = index::writer(c)?;
    let revision = index::search_revision(&db)?;
    db.execute_batch(
        "CREATE TEMP TABLE pending(id INTEGER PRIMARY KEY);
         CREATE TEMP TABLE reconcile_children(
             raw BLOB NOT NULL, id INTEGER NOT NULL, PRIMARY KEY(raw,id)
         ) WITHOUT ROWID;",
    )?;
    for root in roots {
        check_stop()?;
        flush_changes(&mut db, c, pending)?;
        match fs::metadata(root) {
            Ok(m) if m.is_dir() => {}
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => continue,
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("Checking {}", root.display()));
            }
            _ => {
                if let Some(id) = index::find(&db, c, root)? {
                    let tx = db.transaction()?;
                    index::remove(&tx, id)?;
                    tx.commit()?;
                }
                continue;
            }
        }
        let mut tx = db.transaction()?;
        let mut replay = tx.savepoint()?;
        let checkpoint = match ntfs::catch_up(&replay, c, root) {
            Ok(true) => {
                replay.commit()?;
                tx.commit()?;
                continue;
            }
            Ok(false) => {
                replay.commit()?;
                if publish.is_some() { ntfs::checkpoint(root).ok().flatten() } else { None }
            }
            Err(_) => {
                // An incomplete replay may already have changed rows. Compare the
                // directory against the original index before accepting a new cursor.
                replay.rollback()?;
                replay.commit()?;
                check_stop()?;
                ntfs::checkpoint(root).ok().flatten()
            }
        };
        let reconciled = match index::find(&tx, c, root)? {
            Some(id) => reconcile(&tx, c, root, id),
            None => refresh(&tx, c, root),
        };
        if let Err(e) = reconciled {
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
            {
                continue;
            }
            return Err(e).with_context(|| format!("Checking {}", root.display()));
        }
        tx.commit()?;
        if let Some(publish) = publish {
            publish();
        }
        let mut next_publish = Instant::now() + Duration::from_millis(500);
        loop {
            check_stop()?;
            // The watch queue can fill during a volume-wide scan. Apply changes
            // between batches so new folders can be searched before the scan finishes.
            flush_changes(&mut db, c, pending)?;
            let ids = db
                .prepare_cached(
                    "SELECT p.id,coalesce((f.attr & (16 | 1024))=16,0)
                     FROM pending p LEFT JOIN files f ON f.id=p.id LIMIT 64",
                )?
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if ids.is_empty() {
                break;
            }
            let tx = db.transaction()?;
            let next_flush = Instant::now() + Duration::from_millis(50);
            for (id, directory) in ids {
                tx.execute("DELETE FROM pending WHERE id=?", [id])?;
                if directory {
                    let p = index::path(&tx, id)?;
                    reconcile(&tx, c, &p, id)?;
                }
                if Instant::now() >= next_flush
                    && (publish.is_some() || !pending.lock().unwrap().paths.is_empty())
                {
                    break;
                }
            }
            tx.commit()?;
            if let Some(publish) = publish
                && Instant::now() >= next_publish
            {
                publish();
                next_publish = Instant::now() + Duration::from_millis(500);
            }
        }
        if let Some(checkpoint) = checkpoint
            && let Some(id) = index::find(&db, c, root)?
        {
            let tx = db.transaction()?;
            checkpoint.save(&tx, id)?;
            tx.commit()?;
        }
    }
    Ok(index::search_revision(&db)? != revision)
}

fn automatic_offline(c: &Config, roots: &[PathBuf], pending: &Mutex<Pending>) -> Result<bool> {
    // Let small journal replays finish immediately. Longer maintenance yields
    // between short work slices while the existing index serves searches.
    BACKGROUND_PAUSE.set(Some(Instant::now() + Duration::from_millis(100)));
    let mut result = Ok(false);
    for (i, root) in roots.iter().enumerate() {
        match offline(c, std::slice::from_ref(root), pending) {
            Ok(true) => result = Ok(true),
            Ok(false) => {}
            Err(e) if e.is::<DrivePending>() => {
                // The open transaction rolled back. Resume this root and the
                // unvisited ones after the drive change, keeping completed work.
                pending.lock().unwrap().rescan.extend(roots[i..].iter().cloned());
                result = Ok(true);
                break;
            }
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    BACKGROUND_PAUSE.set(None);
    result
}

#[cfg(test)]
#[test]
fn drive_arrival_preempts_background_work_and_keeps_unfinished_roots() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let local = fixture.path().join("local");
    let usb = fixture.path().join("usb");
    fs::create_dir(&local)?;
    fs::create_dir_all(usb.join("photos"))?;
    let file = usb.join("photos/sample.txt");
    fs::write(&file, "usb")?;
    let mut c = Config {
        targets: vec![local.clone()],
        index_dir: Some(fixture.path().join("index")),
        ..Config::default()
    };
    index::rebuild(&c, ntfs::ScanMethod::Directory, |_| {})?;
    let db = index::reader(&c)?;
    let waiting = local.join("offline.txt");
    fs::write(&waiting, "local")?;
    let pending = Mutex::<Pending>::default();
    let controls = Arc::new(Controls::default());
    controls.drives.store(1 << 7, Ordering::Release);
    CONTROL.with(|v| *v.borrow_mut() = Some(controls.clone()));
    let interrupted = automatic_offline(&c, &c.targets, &pending);
    CONTROL.with(|v| *v.borrow_mut() = None);
    interrupted?;
    assert!(pending.lock().unwrap().rescan.contains(&local));
    assert!(index::find(&db, &c, &waiting)?.is_none());
    c.targets.push(usb.clone());
    let update = index::update_roots(&c, 0, std::slice::from_ref(&usb), |_, _| {})?.unwrap();
    assert_eq!(update.attached, [usb.clone()]);
    assert!(index::find(&db, &c, &usb)?.is_some());
    assert!(index::find(&db, &c, &file)?.is_none());
    assert!(scan_changes(&c, &update.attached, &pending, Some(|| {}))?);
    assert!(index::find(&db, &c, &file)?.is_some());
    assert!(index::find(&db, &c, &waiting)?.is_none());
    let resume = std::mem::take(&mut pending.lock().unwrap().rescan);
    assert!(automatic_offline(&c, &resume.into_iter().collect::<Vec<_>>(), &pending)?);
    assert!(index::find(&db, &c, &waiting)?.is_some());
    Ok(())
}

#[cfg(test)]
#[test]
fn rescan_survives_a_full_wake_channel_and_coalesces() {
    let (tx, rx) = mpsc::sync_channel(1);
    let engine = Engine {
        controls: Arc::default(),
        tx,
        join: std::thread::spawn(|| {}),
    };
    engine.tx.send(()).unwrap();
    engine.rescan();
    engine.rescan();
    rx.try_recv().unwrap();
    assert!(engine.controls.rescan_requested.swap(false, Ordering::AcqRel));
    assert!(rx.try_recv().is_err());
    assert_eq!(engine.controls.pending.load(Ordering::Acquire), 0);
    engine.rescan();
    rx.try_recv().unwrap();
    assert!(engine.controls.rescan_requested.swap(false, Ordering::AcqRel));
    engine.join.join().unwrap();
}

#[cfg(test)]
#[test]
fn busy_channel_does_not_postpone_periodic_work_or_path_retries() {
    let now = Instant::now();
    let next = Some(now + REFRESH_PERIOD);
    let (send, recv) = mpsc::sync_channel(1);
    send.send(()).unwrap();
    assert!(matches!(recv.recv_timeout(Duration::ZERO), Ok(())));
    assert!(periodic_due(next, now + REFRESH_PERIOD));
    assert!(!periodic_due(next, now));
    let mut pending = Pending::default();
    let path = PathBuf::from(r"C:\busy.txt");
    let mut time = now;
    for delay in RETRY_SECONDS {
        pending.retry(path.clone(), time, &[]);
        assert!(pending.take_paths(time).is_empty());
        time += Duration::from_secs(delay);
        assert_eq!(pending.next_wake(next), Some(time));
        pending.paths.insert(path.clone());
        assert_eq!(pending.take_paths(time), HashSet::from([path.clone()]));
    }
    pending.retry(path, time, &[]);
    assert_eq!(pending.next_wake(next), next);
    assert!(pending.take_paths(time).is_empty());
}

#[cfg(test)]
#[test]
fn rescan_uses_the_watch_id_when_the_event_has_no_paths() {
    let targets = [PathBuf::from(r"C:\first"), PathBuf::from(r"D:\second")];
    let mut pending = Pending::default();
    queue_rescan(&mut pending, &targets, Some(1), &[]);
    assert_eq!(pending.rescan, HashSet::from([targets[1].clone()]));

    pending.rescan.clear();
    queue_rescan(&mut pending, &targets, None, &[targets[0].join("changed")]);
    assert_eq!(pending.rescan, HashSet::from([targets[0].clone()]));

    queue_rescan(&mut pending, &targets, None, &[]);
    assert_eq!(pending.rescan, HashSet::from(targets));
}

#[cfg(test)]
#[test]
fn invalid_journal_reconciles_existing_rows_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("files");
    fs::create_dir(&root).unwrap();
    let existing = root.join("existing.txt");
    fs::write(&existing, b"existing").unwrap();
    let c = Config {
        targets: vec![root.clone()],
        index_dir: Some(dir.path().join("index")),
        ..Config::default()
    };
    index::rebuild(&c, ntfs::ScanMethod::Directory, |_| {}).unwrap();
    let db = index::writer(&c).unwrap();
    let root_id = index::find(&db, &c, &root).unwrap().unwrap();
    let existing_id = index::find(&db, &c, &existing).unwrap().unwrap();
    let revision = index::search_revision(&db).unwrap().unwrap();
    db.execute("INSERT INTO volume VALUES(?,0,0,0,'old volume')", [root_id]).unwrap();
    assert!(ntfs::catch_up(&db, &c, &root).is_err());
    drop(db);

    let added = root.join("added.txt");
    fs::write(&added, b"added").unwrap();
    let pending = Mutex::new(Pending::default());
    assert!(offline(&c, &c.targets, &pending).unwrap());

    let db = index::reader(&c).unwrap();
    assert_eq!(index::find(&db, &c, &root).unwrap(), Some(root_id));
    assert_eq!(index::find(&db, &c, &existing).unwrap(), Some(existing_id));
    assert!(index::find(&db, &c, &added).unwrap().is_some());
    assert_eq!(index::search_revision(&db).unwrap(), Some(revision + 1));
    drop(db);
    assert!(!offline(&c, &c.targets, &pending).unwrap());
}

#[cfg(test)]
#[test]
fn wide_compact_directory_reconciles_changes_and_keeps_existing_ids() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("files");
    fs::create_dir(&root).unwrap();
    for n in 0..2050 {
        fs::File::create(root.join(format!("file-{n}.txt"))).unwrap();
    }
    let removed = root.join("remove");
    let replaced = root.join("replace.txt");
    for dir in [&removed, &replaced] {
        fs::create_dir(dir).unwrap();
        fs::File::create(dir.join("child.txt")).unwrap();
    }
    let c = Config {
        targets: vec![root.clone()],
        index_dir: Some(fixture.path().join("index")),
        sizes: true,
        ..Config::default()
    };
    index::rebuild(&c, ntfs::ScanMethod::Directory, |_| {}).unwrap();
    let db = index::reader(&c).unwrap();
    let modified = root.join("file-0.txt");
    let id = index::find(&db, &c, &modified).unwrap().unwrap();
    drop(db);

    fs::write(&modified, b"longer").unwrap();
    for dir in [&removed, &replaced] {
        fs::remove_file(dir.join("child.txt")).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    fs::write(&replaced, b"new file").unwrap();

    let pending = Mutex::default();
    assert!(offline(&c, &c.targets, &pending).unwrap());
    assert!(!offline(&c, &c.targets, &pending).unwrap());
    let db = index::reader(&c).unwrap();
    assert_eq!(index::find(&db, &c, &modified).unwrap(), Some(id));
    assert_eq!(crate::search::hit(&db, id).unwrap().size, Some(6));
    assert!(index::find(&db, &c, &removed).unwrap().is_none());
    assert!(
        index::find(&db, &c, &replaced.join("child.txt"))
            .unwrap()
            .is_none()
    );
    let replaced = index::find(&db, &c, &replaced).unwrap().unwrap();
    assert!(!crate::search::hit(&db, replaced).unwrap().directory);
}

#[derive(Clone, Copy)]
pub enum Command {
    Reload = 1,
    Rebuild = 2,
    Fast = 4,
    Stop = 8,
}
#[derive(Default)]
struct Controls {
    pending: AtomicU8,
    // Unlike pending commands, a rescan must not interrupt the current session.
    rescan_requested: AtomicBool,
    drives: AtomicU32,
    not_ready: AtomicU32,
    building: AtomicBool,
}
thread_local! {static CONTROL:std::cell::RefCell<Option<Arc<Controls>>>=const{std::cell::RefCell::new(None)};}
thread_local! {static BACKGROUND_PAUSE: Cell<Option<Instant>> = const { Cell::new(None) };}
const DRIVE_BITS: u32 = (1 << 26) - 1;
#[derive(Debug)]
struct DrivePending;
impl std::fmt::Display for DrivePending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Drive change pending")
    }
}
impl std::error::Error for DrivePending {}

fn drive_pending() -> bool {
    CONTROL.with(|v| {
        v.borrow()
            .as_ref()
            .is_some_and(|c| c.drives.load(Ordering::Acquire) & DRIVE_BITS != 0)
    })
}
pub fn stopping() -> bool {
    CONTROL.with(|v| {
        v.borrow()
            .as_ref()
            .is_some_and(|c| c.pending.load(Ordering::Acquire) != 0)
    })
}
pub fn check_stop() -> Result<()> {
    anyhow::ensure!(!stopping(), "Index operation superseded");
    if BACKGROUND_PAUSE.get().is_some() && drive_pending() {
        return Err(DrivePending.into());
    }
    if let Some(pause) = BACKGROUND_PAUSE.get()
        && Instant::now() >= pause
    {
        let remaining = (pause + Duration::from_millis(48)).saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            std::thread::sleep(remaining);
            anyhow::ensure!(!stopping(), "Index operation superseded");
        }
        BACKGROUND_PAUSE.set(Some(Instant::now() + Duration::from_millis(12)));
    }
    Ok(())
}
pub struct Engine {
    controls: Arc<Controls>,
    tx: SyncSender<()>,
    pub join: std::thread::JoinHandle<()>,
}
impl Engine {
    pub fn retry_mounts(&self, current: u32) -> u32 {
        self.controls.not_ready.swap(0, Ordering::AcqRel) & current
    }

    pub fn drives_changed(&self, mask: u32) {
        // Coalesce device broadcasts without losing a removal followed by a
        // different device arriving on the same drive letter.
        // Re-resolve on later broadcasts too: a drive may acquire a letter
        // before its filesystem becomes available.
        self.controls.drives.fetch_or(mask | (1 << 31), Ordering::AcqRel);
        let _ = self.tx.try_send(());
    }

    pub fn request(&self, cmd: Command) {
        if matches!(cmd, Command::Rebuild) && self.controls.building.load(Ordering::Acquire) {
            return;
        }
        self.controls.pending.fetch_or(cmd as u8, Ordering::AcqRel);
        // A full queue already guarantees a wake. The Win32 message thread must never wait for disk I/O.
        let _ = self.tx.try_send(());
    }
    pub fn rescan(&self) {
        self.controls.rescan_requested.store(true, Ordering::Release);
        let _ = self.tx.try_send(());
    }
}
pub fn start() -> Engine {
    let (tx, rx) = mpsc::sync_channel(1);
    let send = tx.clone();
    let controls = Arc::new(Controls::default());
    let state = controls.clone();
    let join = std::thread::spawn(move || {
        CONTROL.with(|v| *v.borrow_mut() = Some(state.clone()));
        loop {
            let commands = state.pending.swap(0, Ordering::AcqRel);
            if commands & Command::Stop as u8 != 0 {
                break;
            }
            let result = session(&rx, &send, &state, commands);
            state.building.store(false, Ordering::Release);
            if stopping() {
                continue;
            }
            match result {
                Ok(false) => break,
                Ok(true) => continue,
                Err(e) => {
                    status(&format!("Error: {e:#}"));
                    // A noisy drive must not continuously retry a failed whole-volume check.
                    let until = Instant::now() + Duration::from_secs(30);
                    while !stopping() && Instant::now() < until {
                        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                            Err(RecvTimeoutError::Disconnected) => return,
                            Err(_) => break,
                            _ => {}
                        }
                    }
                }
            }
        }
    });
    Engine { controls, tx, join }
}
fn watch(
    c: &Config,
    tx: &SyncSender<()>,
    pending: &Arc<Mutex<Pending>>,
) -> Result<(RecommendedWatcher, Vec<PathBuf>)> {
    let batch = pending.clone();
    let send = tx.clone();
    let exclusions = c.clone();
    let mut w = RecommendedWatcher::new(
        move |event: notify::Result<Event>| {
            let mut batch = batch.lock().unwrap();
            let needs_wake = !batch.has_events();
            match event {
                Ok(e) if !e.need_rescan() => {
                    let ignored = |path: &Path| {
                        index::excluded(&exclusions, path)
                            || index::runtime_artifact(&exclusions, path)
                            || (matches!(e.kind, EventKind::Modify(kind) if !matches!(kind, ModifyKind::Name(_)))
                                && index::runtime_directory(&exclusions, path))
                    };
                    if matches!(e.kind, EventKind::Access(_)) {
                        return;
                    }
                    if matches!(
                        e.kind,
                        EventKind::Modify(ModifyKind::Name(RenameMode::Both))
                    ) && e.paths.len() == 2
                        && batch.moves.len() < 8192
                        && !e.paths.iter().all(|path| ignored(path))
                    {
                        batch.moves.push((e.paths[0].clone(), e.paths[1].clone()));
                    }
                    for p in e.paths {
                        if ignored(&p) {
                            continue;
                        }
                        if let Some(root) = exclusions.targets.iter().find(|r| index::within(&p, r))
                            && !batch.rescan.contains(root)
                        {
                            if batch.paths.len() >= MAX_PATHS {
                                batch.rescan.insert(root.clone());
                                batch.paths.retain(|x| !index::within(x, root));
                            } else {
                                batch.paths.insert(p);
                            }
                        }
                    }
                }
                other => {
                    let (watch_id, paths) = match &other {
                        Ok(e) => (e.attrs.user_data(), &e.paths),
                        Err(e) => (e.user_data(), &e.paths),
                    };
                    queue_rescan(&mut batch, &exclusions.targets, watch_id, paths);
                }
            }
            if needs_wake && batch.has_events() {
                let _ = send.try_send(());
            }
        },
        notify::Config::default(),
    )?;
    let periodic = register_watches(&c.targets, ntfs::storage::can_watch, |path, id| {
        let options = WatchPathConfig::new(RecursiveMode::Recursive).with_user_data(id);
        w.watch_with(path, options).is_ok()
    });
    Ok((w, periodic))
}

fn root_progress(root: &Path, n: u64) {
    status(&format!("Indexing {} {n}", root.display()));
}

fn update_drives(
    c: &Config,
    drives: u32,
    periodic: &[PathBuf],
    controls: &Controls,
    pending: &Mutex<Pending>,
) -> Result<Option<Vec<PathBuf>>> {
    let Some(update) = index::update_roots(c, drives, periodic, root_progress)? else {
        return Ok(None);
    };
    controls.not_ready.fetch_or(update.not_ready, Ordering::AcqRel);
    index_changed();
    if !update.attached.is_empty()
        && scan_changes(c, &update.attached, pending, Some(index_changed))?
    {
        index_changed();
    }
    Ok(Some(update.retained))
}

// USB changes normally affect only the timer list. Preserve every live
// registration, including its overflow ID and any queued notifications.
fn changed_periodic_roots(
    old: &[PathBuf],
    new: &[PathBuf],
    periodic: &[PathBuf],
    mask: u32,
    can_watch: impl Fn(&Path) -> bool,
) -> Option<Vec<PathBuf>> {
    let retained = |p: &PathBuf| !index::drive_changed(p, mask) && old.contains(p) && new.contains(p);
    if old.iter().any(|p| !retained(p) && !periodic.contains(p)) {
        return None;
    }
    let mut updated = Vec::new();
    for root in new {
        if retained(root) {
            if periodic.contains(root) {
                updated.push(root.clone());
            }
        } else if can_watch(root) {
            return None;
        } else {
            updated.push(root.clone());
        }
    }
    Some(updated)
}

#[cfg(test)]
#[test]
fn usb_changes_keep_the_existing_live_watches() {
    let local = [PathBuf::from(r"C:\"), PathBuf::from(r"Z:\work")];
    let usb = PathBuf::from(r"F:\");
    let connected = [local[0].clone(), usb.clone(), local[1].clone()];
    let mask = 1 << (b'F' - b'A');
    let periodic = changed_periodic_roots(&local, &connected, &[], mask, |p| {
        assert_eq!(p, usb);
        false
    })
    .unwrap();
    assert_eq!(periodic, [usb]);
    let removed = changed_periodic_roots(&connected, &local, &periodic, mask, |_| {
        panic!("removal must not probe retained drives")
    });
    assert_eq!(removed, Some(vec![]));
    assert!(changed_periodic_roots(&local, &connected, &[], mask, |_| true).is_none());
}

fn session(
    rx: &Receiver<()>,
    tx: &SyncSender<()>,
    controls: &Controls,
    commands: u8,
) -> Result<bool> {
    let mut c = Config::load()?;
    let pending = Arc::new(Mutex::new(Pending::default()));
    let (mut _watcher, mut periodic) = watch(&c, tx, &pending)?;
    index::reap(&c);
    let fast = commands & Command::Fast as u8 != 0;
    let force = fast || commands & Command::Rebuild as u8 != 0;
    let _broker = if fast && !ntfs::service::available() {
        status("Starting NTFS helper");
        Some(ntfs::service::TemporaryBroker::start().context("Starting elevated NTFS helper")?)
    } else {
        None
    };
    let plan = if force {
        index::GenerationPlan::Rebuild
    } else {
        index::generation_plan(&c)?
    };
    let catch_up = if plan == index::GenerationPlan::Keep {
        c.targets.clone()
    } else if plan == index::GenerationPlan::UpdateRoots {
        // The tray was offline. Only previously indexed roots need catch-up.
        let Some(retained) = update_drives(&c, 0, &periodic, controls, &pending)? else {
            return Ok(true);
        };
        retained
    } else {
        controls.building.store(true, Ordering::Release);
        status("Indexing");
        let (_, migrated) = index::build_generation(
            &c,
            plan == index::GenerationPlan::MigrateOrRebuild,
            if fast {
                ntfs::ScanMethod::Mft
            } else {
                ntfs::ScanMethod::Directory
            },
            |n| status(&format!("Indexing {n}")),
        )?;
        controls.building.store(false, Ordering::Release);
        index_changed();
        if migrated { c.targets.clone() } else { Vec::new() }
    };
    status("Ready");
    if !catch_up.is_empty() && automatic_offline(&c, &catch_up, &pending)? {
        index_changed();
    }
    drop(_broker);
    let mut _preheat = if drive_pending() { None } else { crate::search_cache::preheat(c.clone()) };
    let mut next = (!periodic.is_empty()).then(|| Instant::now() + REFRESH_PERIOD);
    let mut writer = index::LiveWriter::default();
    let mut release_at = None;
    let mut hints = [0; 1024];
    loop {
        if stopping() {
            return Ok(true);
        }
        let drives = controls.drives.swap(0, Ordering::AcqRel);
        if drives != 0 {
            let mut new = c.clone();
            new.resolve()?;
            if c.targets != new.targets
                || new.targets.iter().any(|p| index::drive_changed(p, drives))
            {
                if let Some(updated) = changed_periodic_roots(
                    &c.targets,
                    &new.targets,
                    &periodic,
                    drives,
                    ntfs::storage::can_watch,
                ) {
                    periodic = updated;
                } else {
                    // When live roots change, overlap both watchers on one queue.
                    (_watcher, periodic) = watch(&new, tx, &pending)?;
                }
                match update_drives(&new, drives, &periodic, controls, &pending) {
                    Ok(Some(_)) => {}
                    Ok(None) => return Ok(true),
                    Err(_) if controls.drives.load(Ordering::Acquire) != 0 => {
                        // A device disappeared during enumeration. The transaction
                        // rolled back, so retry from the last committed root set.
                        controls.drives.fetch_or(drives, Ordering::AcqRel);
                        c = new;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                c = new;
                status("Ready");
                _preheat = crate::search_cache::preheat(c.clone());
                next = (!periodic.is_empty())
                    .then(|| next.unwrap_or_else(|| Instant::now() + REFRESH_PERIOD));
            }
            continue;
        }
        // Check before blocking, even if startup or error backoff consumed the wake.
        if controls.rescan_requested.swap(false, Ordering::AcqRel) {
            if offline(&c, &c.targets, &pending)? {
                index_changed();
            }
            if next.is_some() {
                next = Some(Instant::now() + REFRESH_PERIOD);
            }
            continue;
        }
        let wake = pending.lock().unwrap().next_wake(next);
        let deadline = wake.into_iter().chain(release_at).min();
        let first = if let Some(at) = deadline {
            rx.recv_timeout(at.saturating_duration_since(Instant::now()))
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        if periodic_due(release_at, Instant::now()) {
            writer = index::LiveWriter::default();
            release_at = None;
        }
        match first {
            Ok(()) if controls.drives.load(Ordering::Acquire) != 0
                || controls.rescan_requested.load(Ordering::Acquire) => continue,
            // Releasing the idle connection alone needs no change batch.
            Err(RecvTimeoutError::Timeout) if !periodic_due(wake, Instant::now()) => continue,
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(false),
        }
        if stopping() {
            return Ok(true);
        }
        // A continuously nonempty channel may never return Timeout.
        if periodic_due(next, Instant::now()) && controls.drives.load(Ordering::Acquire) == 0 {
            if automatic_offline(&c, &periodic, &pending)? {
                index_changed();
            }
            next = Some(Instant::now() + REFRESH_PERIOD);
        }
        if controls.drives.load(Ordering::Acquire) != 0 {
            continue;
        }
        std::thread::sleep(Duration::from_millis(70));
        if stopping() {
            return Ok(true);
        }
        let (mut paths, moves, rescan) = {
            let mut batch = pending.lock().unwrap();
            let mut rescan = std::mem::take(&mut batch.rescan);
            rescan.retain(|root| c.targets.contains(root));
            if !rescan.is_empty() {
                batch
                    .retries
                    .retain(|p, _| !rescan.iter().any(|r| index::within(p, r)));
            }
            (
                batch.take_paths(Instant::now()),
                std::mem::take(&mut batch.moves),
                rescan,
            )
        };
        paths.retain(|p| !rescan.iter().any(|r| index::within(p, r)));
        if !paths.is_empty() {
            let _lock = index::lock(&c)?;
            if apply_changes(writer.get(&c)?, &c, paths, moves, &pending, &mut hints)? {
                index_changed();
            }
            release_at = Some(Instant::now() + WRITER_IDLE);
        }
        if !rescan.is_empty()
            && automatic_offline(&c, &rescan.into_iter().collect::<Vec<_>>(), &pending)?
        {
            index_changed();
        }
    }
}
fn relocate(db: &Connection, c: &Config, old: &Path, new: &Path) -> Result<()> {
    let (Some(id), Some(dir), Some(name)) =
        (index::find(db, c, old)?, new.parent(), new.file_name())
    else {
        return Ok(());
    };
    let attributes = db.query_row("SELECT attr FROM files WHERE id=?", [id], |r| r.get(0))?;
    if index::excluded(c, new) || index::excluded_entry(c, new, attributes) {
        // Drop the subtree so a move back out in the same batch scans it from disk.
        return index::remove(db, id);
    }
    if let Some(parent) = index::find(db, c, dir)?
        && index::find(db, c, new)?.is_none()
    {
        index::relocate(db, id, parent, name)?;
    }
    Ok(())
}
