use crate::config::{Config, atomic_write};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{
    ffi::{OsStr, OsString},
    fs, io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Component, Path, PathBuf, Prefix},
    time::{Duration, Instant},
};

mod roots;
pub(crate) use roots::{drive_changed, update_roots};

pub const VERSION: i32 = 4;
const MMAP_BYTES: usize = 256 * 1024 * 1024;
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
    if !(name.starts_with("files-")
            && name.ends_with(".db")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'))
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid index generation").into());
    }
    Ok(dir.join(name))
}
fn tune(db: &Connection, c: &Config) -> Result<()> {
    db.busy_timeout(Duration::from_secs(5))?;
    let mmap = if c.mode == "low" { MMAP_BYTES } else { MMAP_BYTES * 2 };
    db.execute_batch(&format!("PRAGMA temp_store=FILE; PRAGMA cache_size=-{}; PRAGMA mmap_size={mmap}; PRAGMA trusted_schema=OFF; PRAGMA threads={}; PRAGMA wal_autocheckpoint={};",c.cache()*1024,c.threads.clamp(1,8),c.checkpoint_pages.clamp(32,16384)))?;
    Ok(())
}

pub fn reader(c: &Config) -> Result<Connection> {
    Ok(active_reader(c)?.1)
}

pub fn active_reader(c: &Config) -> Result<(PathBuf, Connection)> {
    open_active(|| active(c), |path| reader_at(c, path))
}

fn open_active<T>(
    active: impl Fn() -> Result<PathBuf>,
    open: impl Fn(&Path) -> Result<T>,
) -> Result<(PathBuf, T)> {
    let mut path = active()?;
    for _ in 0..2 {
        match open(&path) {
            Ok(reader) => return Ok((path, reader)),
            Err(error) => match active() {
                Ok(next) if next != path => path = next,
                _ => return Err(error),
            },
        }
    }
    let reader = open(&path)?;
    Ok((path, reader))
}

#[cfg(test)]
#[test]
fn active_reader_reopens_a_replaced_generation() {
    use std::cell::Cell;

    let published = Cell::new("files-old.db");
    let (path, value) = open_active(
        || Ok(PathBuf::from(published.get())),
        |path| {
            if path == Path::new("files-old.db") {
                published.set("files-new.db");
                return Err(io::Error::from(io::ErrorKind::NotFound).into());
            }
            Ok(42)
        },
    )
    .unwrap();
    assert_eq!(path, Path::new("files-new.db"));
    assert_eq!(value, 42);

    let attempts = Cell::new(0);
    let error = open_active(|| Ok(path.clone()), |_| {
        attempts.set(attempts.get() + 1);
        Err::<(), _>(io::Error::from(io::ErrorKind::PermissionDenied).into())
    }).unwrap_err();
    assert_eq!(attempts.get(), 1);
    assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::PermissionDenied);
}

#[derive(Debug, PartialEq, Eq)]
pub enum GenerationPlan {
    Keep,
    UpdateRoots,
    MigrateOrRebuild,
    Rebuild,
}

pub fn generation_plan(c: &Config) -> Result<GenerationPlan> {
    use GenerationPlan::*;

    let _lock = lock(c)?;
    let check = || -> Result<GenerationPlan> {
        let path = active(c)?;
        fs::metadata(&path)?;
        // Let SQLite recover a journal left behind by a shutdown.
        let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        tune(&db, c)?;
        let version: i32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version != VERSION {
            return Ok(MigrateOrRebuild);
        }
        let signature: Option<String> = db
            .query_row("SELECT value FROM meta WHERE key='signature'", [], |r| r.get(0))
            .optional()?;
        let desired = self::signature(c)?;
        if signature.as_deref() != Some(&desired) {
            if c.all_drives && roots::compatible_roots(signature.as_deref(), &desired).is_some() {
                return Ok(UpdateRoots);
            }
            return Ok(MigrateOrRebuild);
        }
        ensure_dev_index(&db)?;
        if needs_usn_rebuild(&db, c, version)? {
            return Ok(Rebuild);
        }
        Ok(Keep)
    };
    match check() {
        Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData)
        }) => Ok(MigrateOrRebuild),
        Err(e) if e.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error_code)
            .is_some_and(|code| matches!(
                code, rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            )) => Ok(MigrateOrRebuild),
        result => result.context("Opening the existing index"),
    }
}

fn needs_usn_rebuild(db: &Connection, c: &Config, version: i32) -> Result<bool> {
    if !crate::ntfs::service::available() {
        return Ok(false);
    }
    missing_usable_checkpoint(db, c, version, |root| {
        crate::ntfs::checkpoint(root).ok().flatten().is_some()
    })
}

fn missing_usable_checkpoint(
    db: &Connection,
    c: &Config,
    version: i32,
    journal_available: impl Fn(&Path) -> bool,
) -> Result<bool> {
    let mut has_checkpoint = db.prepare_cached(
        "SELECT 1 FROM files JOIN volume ON volume.root=files.id WHERE files.parent=0 AND files.raw=?",
    )?;
    for root in &c.targets {
        crate::watcher::check_stop()?;
        if crate::ntfs::drive_letter(root).is_none() || excluded(c, root) {
            continue;
        }
        let name = if version == 2 {
            std::borrow::Cow::Owned(raw(root.as_os_str()))
        } else {
            packed(root.as_os_str())
        };
        if has_checkpoint.exists([name.as_ref()])? {
            continue;
        }
        // Probe before scanning, so unavailable journals do not trigger a rebuild at startup.
        let usable = journal_available(root);
        crate::watcher::check_stop()?;
        if usable {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn reader_at(c: &Config, path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    tune(&db, c)?;
    let version: i32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(matches!(version, 2 | 3 | VERSION), "Index version mismatch");
    if version == 2 {
        db.create_scalar_function(
            "pack_old",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                let name =
                    os(ctx.get_raw(0).as_blob()?).map_err(|_| rusqlite::Error::InvalidQuery)?;
                Ok(packed(&name).into_owned())
            },
        )?;
        db.execute_batch("CREATE TEMP VIEW lookup_names AS SELECT id,parent,pack_old(raw) AS raw FROM main.files")?;
    }
    Ok(db)
}

#[cfg(test)]
#[test]
fn reader_mapping_respects_memory_modes() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("index.db");
    let db = Connection::open(&path).unwrap();
    schema(&db).unwrap();
    drop(db);
    for (mode, expected) in [("low", MMAP_BYTES), ("balanced", 2 * MMAP_BYTES)] {
        let config = Config { mode: mode.into(), ..Default::default() };
        let reader = reader_at(&config, &path).unwrap();
        let mapped: usize = reader.pragma_query_value(None, "mmap_size", |r| r.get(0)).unwrap();
        assert_eq!(mapped, expected);
    }
}

#[cfg(test)]
#[test]
fn startup_retries_sharing_violations_and_recovers_corrupt_indexes() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let c = Config {
        index_dir: Some(dir.path().to_owned()),
        ..Config::default()
    };
    assert_eq!(generation_plan(&c).unwrap(), GenerationPlan::MigrateOrRebuild);
    rebuild(&c, crate::ntfs::ScanMethod::Directory, |_| {}).unwrap();
    let path = active(&c).unwrap();
    assert_eq!(generation_plan(&c).unwrap(), GenerationPlan::Keep);

    let held = fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
    assert!(generation_plan(&c).is_err());
    drop(held);
    assert_eq!(generation_plan(&c).unwrap(), GenerationPlan::Keep);

    fs::write(path, b"not a SQLite database").unwrap();
    assert_eq!(generation_plan(&c).unwrap(), GenerationPlan::MigrateOrRebuild);
}

#[cfg(test)]
#[test]
fn startup_rebuilds_only_for_a_usable_missing_usn_checkpoint() {
    let db = Connection::open_in_memory().unwrap();
    schema(&db).unwrap();
    let drive = PathBuf::from(r"X:\");
    let excluded_drive = PathBuf::from(r"Y:\");
    let c = Config {
        targets: vec![drive.join("folder"), excluded_drive.clone(), drive.clone()],
        excluded_drives: vec![excluded_drive],
        ..Config::default()
    };
    let root = put(&db, 0, drive.as_os_str(), 16, None, None, None).unwrap();
    assert!(!missing_usable_checkpoint(&db, &c, VERSION, |_| false).unwrap());
    assert!(missing_usable_checkpoint(&db, &c, VERSION, |p| p == drive).unwrap());

    db.execute("INSERT INTO volume VALUES(?,1,2,3,'volume')", [root]).unwrap();
    assert!(!missing_usable_checkpoint(&db, &c, VERSION, |_| {
        panic!("Only eligible drives without checkpoints should be probed")
    }).unwrap());
}

pub fn writer(c: &Config) -> Result<Connection> {
    writer_at(c, &active(c)?)
}

fn writer_at(c: &Config, path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    tune(&db, c)?;
    if db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))? == VERSION {
        enable_search_changes(&db)?;
        db.execute(
            "DELETE FROM search_changes WHERE seq <= (SELECT seq-? FROM sqlite_sequence WHERE name='search_changes')",
            [SEARCH_CHANGE_WINDOW],
        )?;
    }
    Ok(db)
}

// Keep prepared statements and WAL handles across nearby notification batches.
// The writer lock and transaction still belong to a single batch. A synchronous
// rebuild or compaction can publish another generation between batches.
#[derive(Default)]
pub(crate) struct LiveWriter {
    cached: Option<(PathBuf, Connection, Instant)>,
}

impl LiveWriter {
    pub(crate) fn get(&mut self, c: &Config) -> Result<&mut Connection> {
        let path = active(c)?;
        // Bound mapped pages and run search_changes pruning even under steady load.
        if self.cached.as_ref().is_none_or(|(old, _, opened)| {
            *old != path || opened.elapsed() >= Duration::from_secs(10)
        }) {
            self.cached = None;
            let db = writer_at(c, &path)?;
            self.cached = Some((path, db, Instant::now()));
        }
        Ok(&mut self.cached.as_mut().unwrap().1)
    }
}

#[cfg(test)]
#[test]
fn live_writer_reuses_connections_only_within_one_generation() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().join("watched");
    fs::create_dir(&root)?;
    let c = Config {
        targets: vec![root.clone()],
        index_dir: Some(fixture.path().join("index")),
        ..Config::default()
    };
    rebuild(&c, crate::ntfs::ScanMethod::Directory, |_| {})?;
    let mut writer = LiveWriter::default();
    {
        let _lock = lock(&c)?;
        writer
            .get(&c)?
            .execute_batch("CREATE TEMP TABLE marker(id INTEGER)")?;
    }
    {
        let _lock = lock(&c)?;
        writer
            .get(&c)?
            .execute("INSERT INTO marker VALUES(1)", [])?;
    }
    let file = root.join("new.txt");
    fs::write(&file, "new")?;
    rebuild(&c, crate::ntfs::ScanMethod::Directory, |_| {})?;
    let _lock = lock(&c)?;
    assert!(find(writer.get(&c)?, &c, &file)?.is_some());
    Ok(())
}

pub(crate) const SEARCH_CHANGE_WINDOW: i64 = 100_000;

pub(crate) fn enable_search_changes(db: &Connection) -> Result<()> {
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='search_change_created')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    db.execute_batch(
        "SAVEPOINT search_tracking;
         CREATE TABLE IF NOT EXISTS search_changes (
             seq INTEGER PRIMARY KEY AUTOINCREMENT, id INTEGER NOT NULL UNIQUE, subtree INTEGER NOT NULL
         );
         CREATE TRIGGER IF NOT EXISTS search_change_insert AFTER INSERT ON files BEGIN
             INSERT OR REPLACE INTO search_changes(id,subtree) VALUES(new.id,0);
         END;
         CREATE TRIGGER IF NOT EXISTS search_change_delete AFTER DELETE ON files BEGIN
             INSERT OR REPLACE INTO search_changes(id,subtree) VALUES(old.id,0);
         END;
         CREATE TRIGGER IF NOT EXISTS search_change_update
         AFTER UPDATE OF parent,raw,display,norm,attr,size,mtime,ext ON files
         WHEN old.parent IS NOT new.parent OR old.raw IS NOT new.raw OR old.display IS NOT new.display
              OR old.norm IS NOT new.norm OR old.attr IS NOT new.attr OR old.size IS NOT new.size
              OR old.mtime IS NOT new.mtime OR old.ext IS NOT new.ext
         BEGIN
             INSERT OR REPLACE INTO search_changes(id,subtree) VALUES(new.id,
                 coalesce((SELECT subtree FROM search_changes WHERE id=new.id),0) OR
                 (((old.attr | new.attr)&16)!=0 AND
                 (old.parent IS NOT new.parent OR old.raw IS NOT new.raw OR
                  old.display IS NOT new.display OR (old.attr&16)!=(new.attr&16))));
         END;
         CREATE TRIGGER IF NOT EXISTS search_change_created
         AFTER UPDATE OF created_delta ON files
         WHEN old.ctime IS NOT new.ctime
              AND old.mtime IS new.mtime
         BEGIN
             INSERT OR REPLACE INTO search_changes(id,subtree) VALUES(new.id,
                 coalesce((SELECT subtree FROM search_changes WHERE id=new.id),0));
         END;
         RELEASE search_tracking;",
    )?;
    Ok(())
}

pub(crate) fn search_revision(db: &Connection) -> Result<Option<i64>> {
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='search_change_created')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    Ok(Some(db.query_row(
        "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name='search_changes'),0)",
        [],
        |row| row.get(0),
    )?))
}
pub fn lock(c: &Config) -> Result<fs::File> {
    let dir = c.store()?;
    fs::create_dir_all(&dir)?;
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("writer.lock"))?;
    loop {
        match f.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                crate::watcher::check_stop()?;
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(f)
}
pub const PARENT_INDEX: &str = "CREATE INDEX IF NOT EXISTS by_parent ON files(parent)";
pub(crate) fn dev_directory_condition() -> String {
    let names = crate::config::DEVELOPMENT_FOLDERS
        .iter()
        .map(|name| format!("'{}'", name.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(",");
    format!("parent!=0 AND (attr&16)!=0 AND fold IN ({names})")
}

fn ensure_dev_index(db: &Connection) -> Result<()> {
    db.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS by_dev_name ON files(id) WHERE {}",
        dev_directory_condition()
    ))?;
    Ok(())
}

pub fn schema(db: &Connection) -> Result<()> {
    db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA user_version=4;
    CREATE TABLE files(id INTEGER PRIMARY KEY,parent INTEGER NOT NULL,raw BLOB NOT NULL,display TEXT,norm TEXT,
        name TEXT GENERATED ALWAYS AS (coalesce(display,cast(raw AS TEXT))) VIRTUAL,
        fold TEXT GENERATED ALWAYS AS (coalesce(norm,lower(name))) VIRTUAL,
        ext TEXT,attr INTEGER NOT NULL,size INTEGER,mtime INTEGER,created_delta INTEGER,
        ctime INTEGER GENERATED ALWAYS AS (created_delta+coalesce(mtime,0)) VIRTUAL);
    CREATE VIEW lookup_names AS SELECT id,parent,raw FROM files;
    CREATE TABLE volume(root INTEGER PRIMARY KEY,serial INTEGER,journal INTEGER,next INTEGER,guid TEXT);
    CREATE TABLE refs(root INTEGER,frn INTEGER,id INTEGER,PRIMARY KEY(root,frn,id)) WITHOUT ROWID;
    CREATE INDEX refs_by_id ON refs(id);
    CREATE TRIGGER clean_refs AFTER DELETE ON files WHEN old.attr&16!=0 BEGIN DELETE FROM refs WHERE id=old.id; DELETE FROM volume WHERE root=old.id; END;
    CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT);")?;
    Ok(())
}
pub fn finish(db: &Connection, tri: bool) -> Result<()> {
    db.execute_batch(PARENT_INDEX)?;
    db.execute_batch("CREATE INDEX by_dir_parent ON files(parent) WHERE (attr&16)!=0;")?;
    ensure_dev_index(db)?;
    if tri {
        db.execute_batch("CREATE INDEX by_ext ON files(ext) WHERE ext IS NOT NULL; CREATE INDEX by_parent_name ON files(parent,raw);")?;
        db.execute_batch("CREATE VIRTUAL TABLE grams USING fts5(fold,content='files',content_rowid='id',tokenize='trigram case_sensitive 1',detail=none,columnsize=0);
        INSERT INTO grams(grams) VALUES('rebuild');
        CREATE TRIGGER ins AFTER INSERT ON files BEGIN INSERT INTO grams(rowid,fold) VALUES(new.id,new.fold); END;
        CREATE TRIGGER del AFTER DELETE ON files BEGIN INSERT INTO grams(grams,rowid,fold) VALUES('delete',old.id,old.fold); END;
        CREATE TRIGGER upd AFTER UPDATE OF raw,norm ON files WHEN old.fold!=new.fold BEGIN INSERT INTO grams(grams,rowid,fold) VALUES('delete',old.id,old.fold);INSERT INTO grams(rowid,fold) VALUES(new.id,new.fold); END;")?;
    }
    Ok(())
}
pub(crate) fn packed(name: &OsStr) -> std::borrow::Cow<'_, [u8]> {
    if let Some(s) = name.to_str() {
        return std::borrow::Cow::Borrowed(s.as_bytes());
    }
    let mut b = vec![255];
    b.extend(raw(name));
    std::borrow::Cow::Owned(b)
}
pub(crate) fn unpack(b: &[u8]) -> Result<OsString> {
    if let Some(rest) = b.strip_prefix(&[255]) {
        os(rest)
    } else {
        Ok(std::str::from_utf8(b)?.into())
    }
}
fn spell(name: &OsStr) -> (Option<String>, Option<String>, Option<String>) {
    let text = name.to_string_lossy();

    let ext = Path::new(&*text)
        .extension()
        .map(|x| x.to_string_lossy().to_lowercase())
        .filter(|x| !x.is_empty());
    let norm = (!text.is_ascii())
        .then(|| text.to_lowercase())
        .filter(|value| *value != text.to_ascii_lowercase());
    (
        name.to_str().is_none().then(|| text.into_owned()),
        norm,
        ext,
    )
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
    insert(db, None, parent, name, attr, size, mt, ct)
}
fn insert(
    db: &Connection,
    id: Option<i64>,
    parent: i64,
    name: &OsStr,
    attr: u32,
    size: Option<i64>,
    mt: Option<i64>,
    ct: Option<i64>,
) -> Result<i64> {
    let raw = packed(name);
    let (display, norm, ext) = spell(name);
    db.prepare_cached("INSERT INTO files(id,parent,raw,display,norm,ext,attr,size,mtime,created_delta) VALUES(?,?,?,?,?,?,?,?,?,?)")?.execute(params![id,parent,raw.as_ref(),display,norm,if attr&16==0{ext}else{None},attr,size,mt,ct.map(|v|v-mt.unwrap_or(0))])?;
    Ok(db.last_insert_rowid())
}
fn child(db: &Connection, parent: i64, name: &OsStr) -> Result<Option<i64>> {
    let raw = packed(name);
    Ok(db
        .prepare_cached("SELECT id FROM files WHERE parent=? AND raw=?")?
        .query_row(params![parent, raw.as_ref()], |r| r.get(0))
        .optional()?)
}
#[cfg(test)]
pub fn upsert(
    db: &Connection,
    parent: i64,
    name: &OsStr,
    attr: u32,
    size: Option<i64>,
    mt: Option<i64>,
    ct: Option<i64>,
) -> Result<i64> {
    if let Some(id) = child(db, parent, name)? {
        update_metadata(db, id, attr, size, mt, ct)?;
        return Ok(id);
    }
    put(db, parent, name, attr, size, mt, ct)
}
pub(crate) fn update_metadata(
    db: &Connection,
    id: i64,
    attr: u32,
    size: Option<i64>,
    mt: Option<i64>,
    ct: Option<i64>,
) -> Result<()> {
    db.prepare_cached("UPDATE files SET attr=?1,size=?2,mtime=?3,created_delta=?4 WHERE id=?5 AND (attr IS NOT ?1 OR size IS NOT ?2 OR mtime IS NOT ?3 OR created_delta IS NOT ?4)")?
        .execute(params![attr,size,mt,ct.map(|v|v-mt.unwrap_or(0)),id])?;
    Ok(())
}
pub fn relocate(db: &Connection, id: i64, parent: i64, name: &OsStr) -> Result<()> {
    let raw = packed(name);
    let (display, norm, ext) = spell(name);
    db.execute(
        "UPDATE files SET parent=?1,raw=?2,display=?3,norm=?4,ext=CASE WHEN attr&16=0 THEN ?5 END
         WHERE id=?6 AND (parent IS NOT ?1 OR raw IS NOT ?2 OR display IS NOT ?3 OR norm IS NOT ?4
                          OR ext IS NOT CASE WHEN attr&16=0 THEN ?5 END)",
        params![parent,raw.as_ref(),display,norm,ext,id],
    )?;
    Ok(())
}
pub(crate) fn stamp(t: u64) -> i64 {
    (t / 10_000_000) as i64 - 11_644_473_600
}
pub(crate) fn metadata_entry(
    db: &Connection,
    c: &Config,
    parent: i64,
    name: &OsStr,
    m: &fs::Metadata,
) -> Result<i64> {
    let (attr, size, mt, ct) = file_metadata(c, m);
    put(db, parent, name, attr, size, mt, ct)
}

pub(crate) fn file_metadata(
    c: &Config,
    m: &fs::Metadata,
) -> (u32, Option<i64>, Option<i64>, Option<i64>) {
    let attributes = m.file_attributes();
    (
        if c.attributes {
            attributes
        } else {
            attributes & (16 | 1024)
        },
        (c.sizes && !m.is_dir()).then_some(m.file_size().min(i64::MAX as u64) as i64),
        c.modified.then(|| stamp(m.last_write_time())),
        Some(stamp(m.creation_time())),
    )
}
pub fn excluded(c: &Config, p: &Path) -> bool {
    excluded_by_path(c, p)
        || (!c.excluded_folder_names.is_empty()
            && p.parent().is_some_and(|p| c.excludes_folder_path(p)))
        || (!c.excluded_names.is_empty() && p.parent().is_some_and(|p| c.excludes_name_path(p)))
}
pub(crate) fn excluded_by_path(c: &Config, p: &Path) -> bool {
    within(p, &c.app_home.join("scratch").join(WORK_DIR))
        || c.exclude
        .iter()
        .chain(&c.excluded_drives)
        .any(|v| within(p, v))
}
pub fn excluded_entry(c: &Config, p: &Path, attributes: u32) -> bool {
    let Some(name) = p.file_name() else {
        return false;
    };
    // Name exclusions cover files as well as folders, unlike the folder-only list.
    if !c.excluded_names.is_empty() && c.excludes_name(name) {
        return true;
    }
    if attributes & 16 != 0 {
        c.excludes_folder_name(name)
    } else {
        app_artifact(c, p)
    }
}
fn app_artifact(c: &Config, p: &Path) -> bool {
    let Some((parent, name)) = p.parent().zip(p.file_name().and_then(OsStr::to_str)) else {
        return false;
    };
    if crate::config::is_temp_name(name) {
        return true;
    }
    if ["engine.txt", "index-update.txt", "tray.lock"]
        .iter()
        .any(|entry| name.eq_ignore_ascii_case(entry))
        || name
            .strip_suffix("-journal")
            .unwrap_or(name)
            .eq_ignore_ascii_case(crate::config::DOCUMENT_CACHE_FILE)
    {
        return same_directory(parent, &c.app_home);
    }
    if let Some(suffix) = name.strip_prefix("etilqs_") {
        // SQLite's bundled Win32 VFS uses a 15-character random suffix.
        return suffix.len() == 15
            && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            && parent
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("scratch"))
            && parent
                .parent()
                .is_some_and(|dir| same_directory(dir, &c.app_home));
    }
    (name.eq_ignore_ascii_case("current")
        || name.eq_ignore_ascii_case("writer.lock")
        || (name.starts_with("files-") && generation_file(name).is_some()))
        && same_directory(parent, &c.index_store)
}
pub(crate) fn same_directory(a: &Path, b: &Path) -> bool {
    let a = a.components();
    let b = b.components();
    a.clone().count() == b.clone().count() && a.zip(b).all(|(a, b)| same_component(a, b))
}

pub(crate) fn runtime_directory(c: &Config, path: &Path) -> bool {
    same_directory(path, &c.index_store)
        || same_directory(path, &c.app_home)
        || same_directory(path, &c.app_home.join("scratch"))
}

pub(crate) fn runtime_artifact(c: &Config, path: &Path) -> bool {
    path.parent().is_some_and(|parent| {
        runtime_directory(c, parent) && app_artifact(c, path)
    })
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
    if excluded_entry(c, path, meta.file_attributes()) {
        return Ok(0);
    }
    let name = if parent == 0 {
        path.as_os_str()
    } else {
        path.file_name().context("Invalid name")?
    };
    let root = metadata_entry(db, c, parent, name, &meta)?;
    let mut count = 1;
    // Each open ancestor retains one search handle. Windows fetches names and metadata together.
    let mut stack = Vec::new();
    if meta.is_dir() && meta.file_attributes() & 1024 == 0 {
        match Directory::open(path) {
            Ok(children) => stack.push((root, path.to_owned(), children)),
            Err(e) if parent != 0
                && matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied) => {}
            Err(e) => return Err(e.into()),
        }
    }
    while let Some((id, dir, it)) = stack.last_mut() {
        crate::watcher::check_stop()?;
        let Some(item) = it.next_entry().unwrap_or_default() else {
            stack.pop();
            continue;
        };
        let p = dir.join(&item.name);
        let is_dir = item.attr & 16 != 0;
        if excluded_by_path(c, &p) || excluded_entry(c, &p, item.attr) {
            continue;
        }
        let child = put_scanned_entry(db, c, *id, &item)?;
        count += 1;
        if count % 8192 == 0 {
            progress(count);
        }
        if is_dir
            && item.attr & 1024 == 0
            && let Ok(children) = Directory::open(&p)
        {
            stack.push((child, p, children));
        }
    }
    Ok(count)
}
pub(crate) fn put_scanned_entry(
    db: &Connection,
    c: &Config,
    parent: i64,
    item: &Entry,
) -> Result<i64> {
    let attr = if c.attributes {
        item.attr
    } else {
        item.attr & (16 | 1024)
    };
    put(
        db,
        parent,
        &item.name,
        attr,
        (c.sizes && item.attr & 16 == 0).then_some(item.size),
        c.modified.then_some(item.modified),
        Some(item.created),
    )
}
pub fn path(db: &Connection, id: i64) -> Result<PathBuf> {
    let mut parts = Vec::new();
    let mut cur = id;
    let mut st = db.prepare_cached("SELECT parent,raw FROM lookup_names WHERE id=?")?;
    while cur != 0 {
        ensure!(parts.len() < 16384, "Invalid parent chain");
        let (parent, b): (i64, Vec<u8>) = st.query_row([cur], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let name = unpack(&b)?;
        if parent != 0 {
            validate_component(&name)?;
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

pub(crate) fn validate_component(name: &OsStr) -> Result<()> {
    let part = Path::new(name);
    ensure!(
        part.components().count() == 1 && part.file_name() == Some(name),
        "Invalid file component"
    );
    Ok(())
}
pub fn find(db: &Connection, c: &Config, p: &Path) -> Result<Option<i64>> {
    Ok(locate(db, c, p, &mut [])?.and_then(|(_, id)| id))
}

// Return the parent even when the final component is new. The compact index
// stores only parent IDs in by_parent, so a name lookup can scan many siblings.
pub(crate) fn locate(
    db: &Connection,
    c: &Config,
    p: &Path,
    hints: &mut [i64],
) -> Result<Option<(i64, Option<i64>)>> {
    let Some(root) = c
        .targets
        .iter()
        .filter(|r| within(p, r))
        .min_by_key(|r| r.components().count())
    else {
        return Ok(None);
    };

    let mut parent = 0;
    let mut name = root.as_os_str();
    for part in p.components().skip(root.components().count()) {
        let Some(id) = hinted_child(db, parent, name, hints)? else {
            return Ok(None);
        };
        parent = id;
        name = part.as_os_str();
    }
    Ok(Some((parent, hinted_child(db, parent, name, hints)?)))
}

fn hinted_child(
    db: &Connection,
    parent: i64,
    name: &OsStr,
    hints: &mut [i64],
) -> Result<Option<i64>> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    if hints.is_empty() {
        return child(db, parent, name);
    }
    let mut hash = DefaultHasher::new();
    (parent, name).hash(&mut hash);
    let key = hash.finish() as usize % hints.len();
    let slot = &mut hints[key];
    // Verify both fields in the current transaction. Collisions, renames and
    // row ID reuse after a deletion or rebuild must behave like cache misses.
    if *slot != 0
        && db
            .prepare_cached("SELECT 1 FROM files WHERE id=? AND parent=? AND raw=?")?
            .exists(params![*slot, parent, packed(name).as_ref()])?
    {
        return Ok(Some(*slot));
    }
    let id = child(db, parent, name)?;
    *slot = id.unwrap_or(0);
    Ok(id)
}

#[cfg(test)]
#[test]
fn row_hints_check_both_name_and_parent_after_moves() -> Result<()> {
    let db = Connection::open_in_memory()?;
    schema(&db)?;
    let first = put(&db, 0, "a".as_ref(), 16, None, None, None)?;
    let second = put(&db, 0, "b".as_ref(), 16, None, None, None)?;
    let name = OsStr::new("log.txt");
    let id = put(&db, first, name, 0, None, None, None)?;
    let mut hints = [0; 1];
    assert_eq!(hinted_child(&db, first, name, &mut hints)?, Some(id));
    relocate(&db, id, second, name)?;
    assert_eq!(hinted_child(&db, first, name, &mut hints)?, None);
    assert_eq!(hinted_child(&db, second, name, &mut hints)?, Some(id));
    relocate(&db, id, second, "new.log".as_ref())?;
    let replacement = put(&db, second, name, 0, None, None, None)?;
    assert_eq!(
        hinted_child(&db, second, name, &mut hints)?,
        Some(replacement)
    );
    Ok(())
}

fn windows_name_eq(a: &OsStr, b: &OsStr) -> bool {
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

    if a == b || a.eq_ignore_ascii_case(b) {
        return true;
    }
    let a = a.encode_wide().collect::<Vec<_>>();
    let b = b.encode_wide().collect::<Vec<_>>();
    let result = unsafe {
        CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1)
    };
    result == CSTR_EQUAL
}

fn same_component(a: Component<'_>, b: Component<'_>) -> bool {
    match (a, b) {
        (Component::Prefix(a), Component::Prefix(b)) => match (a.kind(), b.kind()) {
            (Prefix::Disk(a) | Prefix::VerbatimDisk(a), Prefix::Disk(b) | Prefix::VerbatimDisk(b)) => {
                a == b
            }
            (
                Prefix::UNC(server_a, share_a) | Prefix::VerbatimUNC(server_a, share_a),
                Prefix::UNC(server_b, share_b) | Prefix::VerbatimUNC(server_b, share_b),
            ) => windows_name_eq(server_a, server_b) && windows_name_eq(share_a, share_b),
            _ => windows_name_eq(a.as_os_str(), b.as_os_str()),
        },
        (Component::RootDir, Component::RootDir) => true,
        _ => windows_name_eq(a.as_os_str(), b.as_os_str()),
    }
}

pub(crate) fn scope_within(path: &Path, root: &Path) -> bool {
    let mut components = path.components();
    root.components().all(|base| {
        components
            .next()
            .is_some_and(|part| same_component(part, base))
    })
}

pub fn scope_roots(db: &Connection, folder: &Path) -> Result<Vec<(i64, bool)>> {
    const DIRECTORIES: &str = "SELECT f.id,n.raw FROM files f JOIN lookup_names n ON n.id=f.id WHERE f.parent=?1 AND (f.attr&16)!=0";
    let selected = folder.components().collect::<Vec<_>>();
    let mut dirs = db.prepare_cached(DIRECTORIES)?;
    let mut exact = db.prepare_cached(&format!("{DIRECTORIES} AND n.raw=?2"))?;
    let mut roots = dirs.query([0])?;
    let mut anchors = Vec::new();
    let mut inside = Vec::new();
    while let Some(row) = roots.next()? {
        let (id, raw): (i64, Vec<u8>) = (row.get(0)?, row.get(1)?);
        let path = unpack(&raw)?;
        let root = Path::new(&path).components().collect::<Vec<_>>();
        if !root.iter().zip(&selected).all(|(&a, &b)| same_component(a, b)) {
            continue;
        }
        if root.len() > selected.len() {
            // The selected directory may contain independently indexed roots.
            anchors.push((id, true));
        } else {
            inside.push((id, root.len()));
        }
    }
    drop(roots);
    'roots: for (mut id, depth) in inside {
        for component in &selected[depth..] {
            let name = component.as_os_str();
            if let Some(child) = exact
                .query_row(params![id, packed(name).as_ref()], |r| r.get(0))
                .optional()?
            {
                id = child;
                continue;
            }
            let mut rows = dirs.query([id])?;
            let mut found = None;
            while let Some(row) = rows.next()? {
                let raw: Vec<u8> = row.get(1)?;
                if windows_name_eq(&unpack(&raw)?, name) {
                    found = Some(row.get(0)?);
                    break;
                }
            }
            let Some(child) = found else {
                continue 'roots;
            };
            id = child;
        }
        anchors.push((id, false));
    }
    Ok(anchors)
}
pub fn remove(db: &Connection, id: i64) -> Result<()> {
    db.execute("WITH RECURSIVE subtree(id) AS (VALUES(?) UNION SELECT f.id FROM files f JOIN subtree s ON f.parent=s.id) DELETE FROM files WHERE id IN subtree",[id])?;
    Ok(())
}
pub fn has_stored_attributes(db: &Connection) -> Result<bool> {
    let signature: Option<String> = db
        .query_row("SELECT value FROM meta WHERE key='signature'", [], |r| r.get(0))
        .optional()?;
    let Some(signature) = signature else { return Ok(true) };
    let settings: serde_json::Value = serde_json::from_str(&signature)?;
    Ok(settings.get(4).and_then(serde_json::Value::as_bool).unwrap_or(true))
}

pub fn signature(c: &Config) -> Result<String> {
    #[derive(serde::Serialize)]
    #[serde(untagged)]
    enum Exclusions<'a> {
        Paths(&'a [PathBuf]),
        PathsAndFolders {
            paths: &'a [PathBuf],
            folder_names: &'a [String],
        },
        PathsFoldersAndNames {
            paths: &'a [PathBuf],
            folder_names: &'a [String],
            names: &'a [String],
        },
    }
    // Keep the older representations while the newer exclusions stay unused.
    let exclusions = if !c.excluded_names.is_empty() {
        Exclusions::PathsFoldersAndNames {
            paths: &c.exclude,
            folder_names: &c.excluded_folder_names,
            names: &c.excluded_names,
        }
    } else if c.excluded_folder_names.is_empty() {
        Exclusions::Paths(&c.exclude)
    } else {
        Exclusions::PathsAndFolders {
            paths: &c.exclude,
            folder_names: &c.excluded_folder_names,
        }
    };
    Ok(serde_json::to_string(&(
        &c.targets,
        exclusions,
        c.sizes,
        c.modified,
        c.attributes,
        c.trigram,
        // Older generations skipped these directories entirely.
        (&c.app_home, &c.index_store),
    ))?)
}
pub fn rebuild(
    c: &Config,
    method: crate::ntfs::ScanMethod,
    progress: impl FnMut(u64),
) -> Result<u64> {
    Ok(build_generation(c, false, method, progress)?.0)
}
fn migrate(c: &Config, tx: &Connection, progress: &mut impl FnMut(u64)) -> Result<Option<u64>> {
    let Ok(old) = reader(c) else { return Ok(None) };
    let version = old.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))?;
    if !matches!(version, 2 | 3 | VERSION) {
        return Ok(None);
    }
    old.execute_batch("BEGIN")?;
    let sig: String = old.query_row("SELECT value FROM meta WHERE key='signature'", [], |r| {
        r.get(0)
    })?;
    let sig: Vec<serde_json::Value> = serde_json::from_str(&sig)?;
    let desired: Vec<serde_json::Value> = serde_json::from_str(&signature(c)?)?;
    if sig.get(..5) != desired.get(..5)
        || sig.get(6..) != desired.get(6..)
        || needs_usn_rebuild(&old, c, version)?
    {
        return Ok(None);
    }
    let mut st =
        old.prepare("SELECT id,parent,raw,attr,size,mtime,ctime FROM files ORDER BY id")?;
    let mut rows = st.query([])?;
    let mut n = 0;
    while let Some(r) = rows.next()? {
        let bytes = r.get_ref(2)?.as_blob()?;
        let name = if version == 2 {
            os(bytes)?
        } else {
            unpack(bytes)?
        };
        insert(
            tx,
            Some(r.get(0)?),
            r.get(1)?,
            &name,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
        )?;
        n += 1;
        if n % 8192 == 0 {
            crate::watcher::check_stop()?;
            progress(n)
        }
    }
    for (read, write) in [
        (
            "SELECT key,value FROM meta WHERE key LIKE 'source:%'",
            "INSERT OR REPLACE INTO meta VALUES(?,?)",
        ),
        (
            "SELECT root,serial,journal,next,guid FROM volume",
            "INSERT INTO volume VALUES(?,?,?,?,?)",
        ),
        (
            "SELECT r.root,r.frn,r.id FROM refs r JOIN files f ON f.id=r.id WHERE f.attr&16!=0",
            "INSERT OR IGNORE INTO refs VALUES(?,?,?)",
        ),
    ] {
        let mut src = old.prepare(read)?;
        let cols = src.column_count();
        let mut dest = tx.prepare(write)?;
        let mut items = src.query([])?;
        while let Some(r) = items.next()? {
            let args = (0..cols)
                .map(|i| r.get::<_, rusqlite::types::Value>(i))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            dest.execute(rusqlite::params_from_iter(args))?;
        }
    }
    Ok(Some(n))
}

fn scan_root(
    tx: &Connection,
    c: &Config,
    p: &Path,
    method: crate::ntfs::ScanMethod,
    mut progress: impl FnMut(u64),
) -> Result<(u64, bool)> {
    tx.execute_batch("SAVEPOINT mft")?;
    let result = crate::ntfs::build(tx, c, p, method, &mut progress);
    use crate::ntfs::InitialScan;
    let (n, source, mft) = match result {
        Ok(Some(InitialScan::Mft(n))) => {
            tx.execute_batch("RELEASE mft")?;
            (n, "MFT + USN".to_owned(), true)
        }
        Ok(Some(InitialScan::Directory { count, mft_error })) => {
            tx.execute_batch("RELEASE mft")?;
            let source = match mft_error {
                Some(e) => format!("Directory scan + USN (MFT fallback: {e:#})"),
                None => "Directory scan + USN".to_owned(),
            };
            (count, source, false)
        }
        fallback => {
            tx.execute_batch("ROLLBACK TO mft; RELEASE mft")?;
            crate::watcher::check_stop()?;
            let source = match fallback {
                Err(e) => format!("Directory fallback: {e:#}"),
                _ if !crate::ntfs::storage::can_watch(p) => "Periodic directory scan".to_owned(),
                _ => "Directory notifications".to_owned(),
            };
            (
                walk(tx, c, p, 0, &mut progress)?,
                source,
                false,
            )
        }
    };
    tx.execute(
        "INSERT OR REPLACE INTO meta VALUES(?,?)",
        params![format!("source:{}", p.display()), source],
    )?;
    Ok((n, mft))
}

pub fn build_generation(
    c: &Config,
    allow_migration: bool,
    method: crate::ntfs::ScanMethod,
    mut progress: impl FnMut(u64),
) -> Result<(u64, bool)> {
    let before = active(c).ok();
    let _lock = lock(c)?;
    if active(c).ok() != before
        && let Ok(db) = reader(c)
        && db
            .query_row("SELECT value FROM meta WHERE key='signature'", [], |r| {
                r.get::<_, String>(0)
            })
            .ok()
            == Some(signature(c)?)
    {
        return Ok((
            db.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?,
            false,
        ));
    }
    let dir = c.store()?;
    if let Some(name) = active(c)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
    {
        cleanup(&dir, &name);
    }
    let name = generation_name()?;
    let dest = dir.join(&name);
    let build = (|| -> Result<(u64, bool)> {
        create_database_file(&dest)?;
        let mut db = Connection::open(&dest)?;
        tune(&db, c)?;
        schema(&db)?;
        db.progress_handler(8192, Some(crate::watcher::stopping));
        let tx = db.transaction()?;
        let migrated = if allow_migration {
            tx.execute_batch("SAVEPOINT migrate")?;
            match migrate(c, &tx, &mut progress) {
                Ok(result) => {
                    tx.execute_batch("RELEASE migrate")?;
                    result
                }
                Err(_) => {
                    tx.execute_batch("ROLLBACK TO migrate; RELEASE migrate")?;
                    crate::watcher::check_stop()?;
                    None
                }
            }
        } else {
            None
        };
        let mut total = migrated.unwrap_or(0);
        let mut done: Vec<(&Path, Option<u64>)> = vec![];
        let mut roots = c.targets.clone();
        roots.sort_by_key(|r| r.components().count());
        for p in roots.iter().filter(|_| migrated.is_none()) {
            ensure!(p.is_absolute(), "Expected absolute root: {}", p.display());
            if done.iter().any(|(r, _)| within(p, r)) || excluded(c, p) {
                continue;
            }
            if !p.is_dir() {
                continue;
            }
            let (n, mft) = scan_root(&tx, c, p, method, |n| progress(total + n))?;
            total += n;
            done.push((p, mft.then_some(n)));
        }
        if migrated.is_none() && done.is_empty() && !c.targets.is_empty() {
            bail!("No accessible indexing roots");
        }
        tx.execute("INSERT INTO meta VALUES('signature',?)", [signature(c)?])?;
        finish(&tx, c.trigram)?;
        if migrated.is_none() {
            for (root, mft_count) in done {
                if let Some(n) = crate::ntfs::finish_initial(&tx, c, root, mft_count.is_some())? {
                    total = total - mft_count.unwrap_or(0) + n;
                }
            }
        }
        enable_search_changes(&tx)?;
        tx.commit()?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_checkpoint(TRUNCATE);")?;
        drop(db);
        atomic_write(&dir.join("current"), name.as_bytes())?;
        Ok((total, migrated.is_some()))
    })();
    if build.is_err() {
        let _ = fs::remove_file(&dest);
    } else {
        cleanup(&dir, &name);
    }
    build
}

pub fn compact(c: &Config) -> Result<(PathBuf, u64, u64)> {
    let _lock = lock(c)?;
    let source = active(c)?;
    let dir = c.store()?;
    let name = generation_name()?;
    let destination = dir.join(&name);
    let db = reader_at(c, &source)?;
    let page_size: u64 = db.pragma_query_value(None, "page_size", |row| row.get(0))?;
    let pages: u64 = db.pragma_query_value(None, "page_count", |row| row.get(0))?;
    let result = (|| -> Result<u64> {
        create_database_file(&destination)?;
        db.execute(
            "VACUUM INTO ?",
            [destination.to_str().context("Invalid index path")?],
        )?;
        let compacted = Connection::open_with_flags(&destination, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        if compacted.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))? == VERSION {
            enable_search_changes(&compacted)?;
            ensure_dev_index(&compacted)?;
        }
        compacted.execute_batch("PRAGMA journal_mode=WAL")?;
        drop(compacted);
        let size = fs::metadata(&destination)?.len();
        atomic_write(&dir.join("current"), name.as_bytes())?;
        Ok(size)
    })();
    drop(db);
    match result {
        Ok(size) => {
            cleanup(&dir, &name);
            Ok((destination, page_size * pages, size))
        }
        Err(error) => {
            let _ = fs::remove_file(&destination);
            Err(error)
        }
    }
}

fn create_database_file(path: &Path) -> Result<()> {
    let file = fs::OpenOptions::new().write(true).read(true).create_new(true).open(path)?;
    // SQLite sees ordinary pages. Volumes without transparent compression
    // keep the file uncompressed. WAL and shared memory are created by SQLite.
    crate::config::enable_compression(&file);
    Ok(())
}

fn generation_name() -> Result<String> {
    Ok(format!(
        "files-{}-{}.db",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ))
}

fn generation_file(name: &str) -> Option<(&str, &str)> {
    let (stem, suffix) = name.split_once(".db")?;
    let (pid, timestamp) = stem.strip_prefix("files-")?.split_once('-')?;
    (pid.parse::<u32>().is_ok()
        && timestamp.parse::<u128>().is_ok()
        && (matches!(suffix, "" | "-wal" | "-shm" | "-journal" | ".search-lock")
            || [".search-", ".search-v2-", ".search-v3-", ".search-v4-", ".search-v5-"].iter().any(|prefix|
                suffix.strip_prefix(prefix).is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())))))
    .then_some((stem, suffix))
}
fn cleanup(dir: &Path, active: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let filename = e.file_name();
        let name = filename.to_string_lossy();
        let Some((stem, suffix)) = generation_file(&name) else {
            continue;
        };
        let base = format!("{stem}.db");
        if base == active {
            continue;
        }
        if suffix.is_empty() || !dir.join(base).exists() {
            // Sharing violations deliberately leave an open SQLite snapshot alive.
            let _ = fs::remove_file(e.path());
        }
    }
}
pub fn reap(c: &Config) {
    if let Ok(dir) = c.store()
        && let Ok(lock) = fs::OpenOptions::new()
            .write(true)
            .open(dir.join("writer.lock"))
        && lock.try_lock().is_ok()
    {
        if let Ok(active) = active(c)
            && let Some(current) = active.file_name()
        {
            cleanup(&dir, &current.to_string_lossy());
        }
    }
}
pub struct ReaderCleanup<'a>(pub &'a Config);
impl Drop for ReaderCleanup<'_> {
    fn drop(&mut self) {
        reap(self.0)
    }
}
pub fn sources(db: &Connection) -> Result<std::collections::BTreeMap<String, String>> {
    Ok(db
        .prepare("SELECT substr(key,8),value FROM meta WHERE key LIKE 'source:%'")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}
const WORK_DIR: &str = ".rseeklite-work";

pub(crate) fn scratch() -> Result<PathBuf> {
    Ok(crate::config::home()?.join("scratch").join(WORK_DIR))
}

pub fn temp_dir() -> Result<()> {
    let dir = scratch()?;
    fs::create_dir_all(&dir)?;
    let name = crate::tray::wide(dir);
    // Called before spawning threads or opening any SQLite connection. SQLite copies this string.
    let rc =
        unsafe { rusqlite::ffi::sqlite3_win32_set_directory(2, name.as_ptr().cast_mut().cast()) };
    ensure!(rc == 0, "Cannot configure SQLite temporary directory");
    Ok(())
}
pub(crate) struct Directory {
    handle: windows_sys::Win32::Foundation::HANDLE,
    first: Option<windows_sys::Win32::Storage::FileSystem::WIN32_FIND_DATAW>,
}
pub(crate) struct Entry {
    pub name: OsString,
    pub attr: u32,
    pub size: i64,
    pub created: i64,
    pub modified: i64,
}
impl Directory {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        use std::path::{Component, Prefix};
        use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*};
        let mut pattern = Vec::new();
        let pattern_path = path.join("*");
        let name = pattern_path.as_os_str().encode_wide();
        match path.components().next() {
            Some(Component::Prefix(p)) => match p.kind() {
                Prefix::Disk(_) => {
                    pattern.extend([92, 92, 63, 92]);
                    pattern.extend(name);
                }
                Prefix::UNC(..) => {
                    pattern.extend([92, 92, 63, 92, 85, 78, 67, 92]);
                    pattern.extend(name.skip(2));
                }
                _ => pattern.extend(name),
            },
            _ => pattern.extend(name),
        }
        pattern.push(0);
        let mut data = WIN32_FIND_DATAW::default();
        // Synchronous Win32 enumeration fills our caller-owned record.
        let open = |flags, data: &mut WIN32_FIND_DATAW| unsafe {
            FindFirstFileExW(
                pattern.as_ptr(),
                FindExInfoBasic,
                (data as *mut WIN32_FIND_DATAW).cast(),
                FindExSearchNameMatch,
                std::ptr::null(),
                flags,
            )
        };
        let mut handle = open(FIND_FIRST_EX_LARGE_FETCH, &mut data);
        if handle == INVALID_HANDLE_VALUE
            && matches!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(50 | 87)
            )
        {
            handle = open(0, &mut data);
        }
        if handle == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
                return Ok(Self { handle, first: None });
            }
            return Err(error);
        }
        Ok(Self {
            handle,
            first: Some(data),
        })
    }

    pub(crate) fn next_entry(&mut self) -> io::Result<Option<Entry>> {
        use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*};
        if self.handle == INVALID_HANDLE_VALUE {
            return Ok(None);
        }
        loop {
            let data = if let Some(first) = self.first.take() {
                first
            } else {
                let mut data = WIN32_FIND_DATAW::default();
                if unsafe { FindNextFileW(self.handle, &mut data) } == 0 {
                    let error = io::Error::last_os_error();
                    return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                        Ok(None)
                    } else {
                        Err(error)
                    };
                }
                data
            };
            let name = &data.cFileName[..data
                .cFileName
                .iter()
                .position(|x| *x == 0)
                .unwrap_or(data.cFileName.len())];
            if matches!(name, [46] | [46, 46]) {
                continue;
            }
            let timestamp = |f: windows_sys::Win32::Foundation::FILETIME| {
                stamp((u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime))
            };
            let size = ((u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow))
                .min(i64::MAX as u64) as i64;
            return Ok(Some(Entry {
                name: OsString::from_wide(name),
                attr: data.dwFileAttributes,
                size,
                created: timestamp(data.ftCreationTime),
                modified: timestamp(data.ftLastWriteTime),
            }));
        }
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        if self.handle != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            unsafe {
                windows_sys::Win32::Storage::FileSystem::FindClose(self.handle);
            }
        }
    }
}
