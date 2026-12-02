use crate::config::{Config, atomic_write};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
    ffi::{OsStr, OsString},
    fs,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
    time::Duration,
};

pub const VERSION: i32 = 2;
pub fn raw(s: &OsStr) -> Vec<u8> {
    s.encode_wide().flat_map(u16::to_le_bytes).collect()
}
pub fn os(b: &[u8]) -> Result<OsString> {
    ensure!(b.len() % 2 == 0, "Malformed UTF-16");
    Ok(OsString::from_wide(
        &b.chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect::<Vec<_>>(),
    ))
}
pub fn active(c: &Config) -> Result<PathBuf> {
    let dir = c.store()?;
    let name =
        fs::read_to_string(dir.join("current")).context("Index unavailable; run --reindex")?;
    ensure!(
        name.starts_with("files-")
            && name.ends_with(".db")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'),
        "Invalid index generation"
    );
    Ok(dir.join(name))
}
fn tune(db: &Connection, c: &Config) -> Result<()> {
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch(&format!("PRAGMA temp_store=FILE; PRAGMA cache_size=-{}; PRAGMA mmap_size=268435456; PRAGMA trusted_schema=OFF; PRAGMA threads={}; PRAGMA wal_autocheckpoint={};",c.cache()*1024,c.threads.clamp(1,8),c.checkpoint_pages.clamp(32,16384)))?;
    Ok(())
}
pub fn reader(c: &Config) -> Result<Connection> {
    let db = Connection::open_with_flags(
        active(c)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    tune(&db, c)?;
    ensure!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))? == VERSION,
        "Index version mismatch"
    );
    Ok(db)
}
pub fn writer(c: &Config) -> Result<Connection> {
    let db = Connection::open_with_flags(active(c)?, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    tune(&db, c)?;
    Ok(db)
}
pub fn lock(c: &Config) -> Result<fs::File> {
    let dir = c.store()?;
    fs::create_dir_all(&dir)?;
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("writer.lock"))?;
    f.lock().context("Cannot lock index writer")?;
    Ok(f)
}
pub fn schema(db: &Connection) -> Result<()> {
    db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA user_version=2;
    CREATE TABLE files(id INTEGER PRIMARY KEY AUTOINCREMENT,parent INTEGER NOT NULL,raw BLOB NOT NULL,name TEXT NOT NULL,fold TEXT NOT NULL,ext TEXT NOT NULL,attr INTEGER NOT NULL,size INTEGER,mtime INTEGER,ctime INTEGER);

    CREATE TABLE volume(root INTEGER PRIMARY KEY,serial INTEGER,journal INTEGER,next INTEGER,guid TEXT);
    CREATE TABLE refs(root INTEGER,frn INTEGER,id INTEGER,PRIMARY KEY(root,frn,id)) WITHOUT ROWID;
    CREATE TRIGGER clean_refs AFTER DELETE ON files BEGIN DELETE FROM refs WHERE id=old.id; DELETE FROM volume WHERE root=old.id; END; CREATE INDEX refs_by_id ON refs(id); CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT);")?;
    Ok(())
}
pub fn finish(db: &Connection, tri: bool) -> Result<()> {
    db.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS by_parent ON files(parent,raw);CREATE INDEX by_size ON files(size);CREATE INDEX by_date ON files(mtime);CREATE INDEX by_name ON files(fold); CREATE INDEX by_ext ON files(ext,fold);")?;
    if tri {
        db.execute_batch("CREATE VIRTUAL TABLE grams USING fts5(fold,content='files',content_rowid='id',tokenize='trigram case_sensitive 1');
    INSERT INTO grams(grams) VALUES('rebuild');
    CREATE TRIGGER ins AFTER INSERT ON files BEGIN INSERT INTO grams(rowid,fold) VALUES(new.id,new.fold);END;
    CREATE TRIGGER del AFTER DELETE ON files BEGIN INSERT INTO grams(grams,rowid,fold) VALUES('delete',old.id,old.fold);END;
    CREATE TRIGGER upd AFTER UPDATE OF fold ON files WHEN old.fold!=new.fold BEGIN INSERT INTO grams(grams,rowid,fold) VALUES('delete',old.id,old.fold);INSERT INTO grams(rowid,fold) VALUES(new.id,new.fold);END;")?;
    }
    Ok(())
}
pub fn put(
    db: &Connection,
    parent: i64,
    name: &OsStr,
    attr: u32,
    size: Option<i64>,
    mt: Option<i64>,
    ct: Option<i64>,
) -> Result<i64> {
    let text = name.to_string_lossy();
    let fold = text.to_lowercase();
    let ext = if attr & 16 == 0 {
        Path::new(&*text)
            .extension()
            .map(|x| x.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    } else {
        String::new()
    };
    Ok(db.prepare_cached("INSERT INTO files(parent,raw,name,fold,ext,attr,size,mtime,ctime) VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT DO UPDATE SET name=excluded.name,fold=excluded.fold,ext=excluded.ext,attr=excluded.attr,size=excluded.size,mtime=excluded.mtime,ctime=excluded.ctime RETURNING id")?.query_row(params![parent,raw(name),text,fold,ext,attr,size,mt,ct],|r|r.get(0))?)
}
fn stamp(t: u64) -> i64 {
    (t / 10_000_000) as i64 - 11644473600
}
pub fn entry(
    db: &Connection,
    c: &Config,
    p: &Path,
    parent: i64,
    name: &OsStr,
    m: &fs::Metadata,
) -> Result<i64> {
    let attr = m.file_attributes();
    let attr = if c.attributes {
        attr
    } else {
        attr & (16 | 1024)
    };
    let _ = p;
    put(
        db,
        parent,
        name,
        attr,
        (c.sizes && !m.is_dir()).then_some(m.file_size().min(i64::MAX as u64) as i64),
        c.modified.then(|| stamp(m.last_write_time())),
        Some(stamp(m.creation_time())),
    )
}
pub fn excluded(c: &Config, p: &Path) -> bool {
    c.exclude
        .iter()
        .chain(&c.internal_exclude)
        .any(|v| within(p, v))
}
pub fn within(p: &Path, base: &Path) -> bool {
    let mut a = p.components();
    base.components().all(|b| {
        a.next().is_some_and(|v| {
            v == b
                || v.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
        })
    })
}
pub fn walk(
    db: &Connection,
    c: &Config,
    path: &Path,
    parent: i64,
    progress: &mut impl FnMut(u64),
) -> Result<u64> {
    if excluded(c, path) {
        return Ok(0);
    }
    let meta = fs::symlink_metadata(path)?;
    let name = if parent == 0 {
        path.as_os_str()
    } else {
        path.file_name().context("Invalid name")?
    };
    let root = entry(db, c, path, parent, name, &meta)?;
    let mut count = 1;
    // Keep only open ancestor enumerators, including for directories with millions of siblings.
    let mut stack = Vec::new();
    if meta.is_dir() && meta.file_attributes() & 1024 == 0 {
        stack.push((root, fs::read_dir(path)?));
    }
    while let Some((id, it)) = stack.last_mut() {
        crate::watcher::check_stop()?;
        let Some(item) = it.next() else {
            stack.pop();
            continue;
        };
        let Ok(item) = item else { continue };
        let p = item.path();
        if excluded(c, &p) {
            continue;
        }
        let Ok(m) = item.metadata() else { continue };
        let child = entry(db, c, &p, *id, &item.file_name(), &m)?;
        count += 1;
        if count % 8192 == 0 {
            progress(count)
        }
        if m.is_dir()
            && m.file_attributes() & 1024 == 0
            && let Ok(children) = fs::read_dir(&p)
        {
            stack.push((child, children));
        }
    }
    Ok(count)
}
pub fn path(db: &Connection, id: i64) -> Result<PathBuf> {
    let mut parts = Vec::new();
    let mut cur = id;
    let mut st = db.prepare_cached("SELECT parent,raw FROM files WHERE id=?")?;
    while cur != 0 {
        ensure!(parts.len() < 16384, "Invalid parent chain");
        let (parent, b): (i64, Vec<u8>) = st.query_row([cur], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let name = os(&b)?;
        if parent != 0 {
            ensure!(
                Path::new(&name).components().count() == 1
                    && Path::new(&name).file_name() == Some(&name),
                "Invalid file component"
            );
        }
        parts.push(name);
        cur = parent;
    }
    let mut p = PathBuf::new();
    for part in parts.into_iter().rev() {
        p.push(part)
    }
    Ok(p)
}
pub fn find(db: &Connection, c: &Config, p: &Path) -> Result<Option<i64>> {
    let Some(root) = c
        .targets
        .iter()
        .filter(|r| within(p, r))
        .min_by_key(|r| r.components().count())
    else {
        return Ok(None);
    };
    let mut st = db.prepare_cached("SELECT id FROM files WHERE parent=? AND raw=?")?;
    let mut parent = 0;
    for name in std::iter::once(root.as_os_str()).chain(
        p.components()
            .skip(root.components().count())
            .map(|v| v.as_os_str()),
    ) {
        let Some(id) = st
            .query_row(params![parent, raw(name)], |r| r.get(0))
            .optional()?
        else {
            return Ok(None);
        };
        parent = id;
    }
    Ok(Some(parent))
}
pub fn remove(db: &Connection, id: i64) -> Result<()> {
    db.execute("WITH RECURSIVE subtree(id) AS (VALUES(?) UNION SELECT f.id FROM files f JOIN subtree s ON f.parent=s.id) DELETE FROM files WHERE id IN subtree",[id])?;
    Ok(())
}
pub fn signature(c: &Config) -> Result<String> {
    Ok(serde_json::to_string(&(
        &c.targets,
        &c.exclude,
        c.sizes,
        c.modified,
        c.attributes,
        c.trigram,
        crate::ntfs::service::available(),
    ))?)
}
pub fn rebuild(c: &Config, mut progress: impl FnMut(u64)) -> Result<u64> {
    let _lock = lock(c)?;
    let dir = c.store()?;
    let name = format!(
        "files-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    );
    let dest = dir.join(&name);
    let build = (|| -> Result<u64> {
        let mut db = Connection::open(&dest)?;
        tune(&db, c)?;
        schema(&db)?;
        db.progress_handler(8192, Some(crate::watcher::stopping));
        let tx = db.transaction()?;
        let mut total = 0;
        let mut done: Vec<&Path> = vec![];
        let mut roots = c.targets.clone();
        roots.sort_by_key(|r| r.components().count());
        for p in &roots {
            ensure!(p.is_absolute(), "Expected absolute root: {}", p.display());
            if done.iter().any(|r| within(p, r)) || excluded(c, p) {
                continue;
            }
            if !p.is_dir() {
                continue;
            }
            tx.execute_batch("SAVEPOINT mft")?;
            let n = match crate::ntfs::build(&tx, c, p) {
                Ok(Some(n)) => {
                    tx.execute_batch("RELEASE mft")?;
                    n
                }
                _ => {
                    tx.execute_batch("ROLLBACK TO mft; RELEASE mft")?;
                    walk(&tx, c, p, 0, &mut |n| progress(total + n))?
                }
            };
            total += n;
            done.push(p);
        }
        if done.is_empty() && !c.targets.is_empty() {
            bail!("No accessible indexing roots");
        }
        tx.execute("INSERT INTO meta VALUES('signature',?)", [signature(c)?])?;
        finish(&tx, c.trigram)?;
        tx.commit()?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_checkpoint(TRUNCATE);")?;
        drop(db);
        atomic_write(&dir.join("current"), name.as_bytes())?;
        Ok(total)
    })();
    if build.is_err() {
        let _ = fs::remove_file(&dest);
    } else {
        cleanup(&dir, &name);
    }
    build
}
fn cleanup(dir: &Path, active: &str) {
    // Keep open reader snapshots alive. Windows rejects removal while SQLite holds the file.
    if let Ok(files) = fs::read_dir(dir) {
        for f in files.flatten() {
            let n = f.file_name();
            let n = n.to_string_lossy();
            if n != active
                && n.starts_with("files-")
                && n.ends_with(".db")
                && n[6..n.len() - 3]
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b'-')
            {
                let _ = fs::remove_file(f.path());
            }
        }
    }
}
