//! Raw volume handles are opened only for drive letters. The optional elevated
//! indexer opens these handles before impersonating its linked, unelevated token.
//! Path lookup, directory enumeration, settings and all index writes then run
//! with the interactive user's access checks.
use crate::{config::Config, index};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr,
};
use windows_sys::Win32::{
    Foundation::*,
    Security::*,
    Storage::FileSystem::*,
    System::{IO::DeviceIoControl, Ioctl::*, Threading::*},
};

pub mod service;
thread_local! {static VOLUMES:RefCell<HashMap<u8,File>>=RefCell::new(HashMap::new());}
fn volume(letter: u8) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(7)
        .open(format!(r"\\.\{}:", letter as char))
}
fn ioctl(f: &File, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    // Synchronous handle; both borrowed buffers remain live until DeviceIoControl returns.
    if unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            code,
            input.as_ptr().cast(),
            input.len() as u32,
            out.as_mut_ptr().cast(),
            out.len() as u32,
            &mut n,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}
fn u64at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn u32at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
pub struct Record {
    pub frn: u64,
    pub parent: u64,
    pub attr: u32,
    pub reason: u32,
    pub name: OsString,
}
pub fn records(mut bytes: &[u8], mut visit: impl FnMut(Record) -> Result<()>) -> Result<()> {
    while !bytes.is_empty() {
        crate::watcher::check_stop()?;
        ensure!(bytes.len() >= 60, "Truncated USN record");
        let len = u32at(bytes, 0) as usize;
        ensure!(
            len >= 60 && len <= bytes.len() && bytes[4..6] == [2, 0],
            "Unsupported USN record"
        );
        let n = u16::from_le_bytes([bytes[56], bytes[57]]) as usize;
        let pos = u16::from_le_bytes([bytes[58], bytes[59]]) as usize;
        ensure!(
            pos >= 60 && n % 2 == 0 && pos + n <= len,
            "Invalid USN filename"
        );
        visit(Record {
            frn: u64at(bytes, 8),
            parent: u64at(bytes, 16),
            attr: u32at(bytes, 52),
            reason: u32at(bytes, 40),
            name: index::os(&bytes[pos..pos + n])?,
        })?;
        bytes = &bytes[len..];
    }
    Ok(())
}
struct Journal {
    serial: i64,
    id: i64,
    first: i64,
    next: i64,
}
fn journal(f: &File) -> Result<Journal> {
    let mut buf = [0u8; 256];
    ensure!(
        ioctl(f, FSCTL_GET_NTFS_VOLUME_DATA, &[], &mut buf)? >= 8,
        "Missing NTFS serial"
    );
    let serial = u64at(&buf, 0) as i64;
    ensure!(
        ioctl(f, FSCTL_QUERY_USN_JOURNAL, &[], &mut buf)? >= 32,
        "Missing journal header"
    );
    Ok(Journal {
        serial,
        id: u64at(&buf, 0) as i64,
        first: (u64at(&buf, 8) as i64).max(u64at(&buf, 24) as i64),
        next: u64at(&buf, 16) as i64,
    })
}
fn directory(f: &File, frn: u64) -> io::Result<PathBuf> {
    let descriptor = FILE_ID_DESCRIPTOR {
        dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: frn as i64 },
    };
    // OpenFileById performs the caller's FILE_LIST_DIRECTORY access check. No backup privilege is enabled.
    let h = unsafe {
        OpenFileById(
            f.as_raw_handle(),
            &descriptor,
            FILE_LIST_DIRECTORY,
            7,
            ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let h = unsafe { OwnedHandle::from_raw_handle(h) };
    let mut buf = vec![0; 512];
    loop {
        let n = unsafe {
            GetFinalPathNameByHandleW(h.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
        } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n >= buf.len() {
            buf.resize(n + 1, 0);
            continue;
        }
        let v = &buf[..n];
        let plain = if v.starts_with(&[92, 92, 63, 92]) {
            &v[4..]
        } else {
            v
        };
        return Ok(OsString::from_wide(plain).into());
    }
}
fn ensure_dir(db: &Connection, c: &Config, root: &Path, p: &Path) -> Result<Option<i64>> {
    if let Some(id) = index::find(db, c, p)? {
        return Ok(Some(id));
    }
    if !index::within(p, root) || p == root || index::excluded(c, p) {
        return Ok(None);
    }
    let Some(up) = p.parent() else {
        return Ok(None);
    };
    let Some(parent) = ensure_dir(db, c, root, up)? else {
        return Ok(None);
    };
    // Do not expose descendants reached by ID through an unreadable parent or junction.
    if fs::read_dir(up).is_err() {
        return Ok(None);
    }
    let Ok(m) = fs::symlink_metadata(p) else {
        return Ok(None);
    };
    if m.file_attributes() & 1024 != 0 {
        return Ok(None);
    }
    Ok(Some(index::entry(
        db,
        c,
        p,
        parent,
        p.file_name().unwrap(),
        &m,
    )?))
}
pub fn build(db: &Connection, c: &Config, p: &Path) -> Result<Option<u64>> {
    let s = p.as_os_str().to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() != 3 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return Ok(None);
    }
    let letter = bytes[0].to_ascii_uppercase();
    let f = VOLUMES
        .with(|v| v.borrow().get(&letter).and_then(|f| f.try_clone().ok()))
        .or_else(|| volume(letter).ok());
    if f.is_none() && service::available() {
        return Ok(Some(service::initial(db, c, p)?));
    }
    let Some(f) = f else { return Ok(None) };
    let Ok(j) = journal(&f) else { return Ok(None) };
    db.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS by_parent ON files(parent,raw)")?;
    let root = index::entry(db, c, p, 0, p.as_os_str(), &fs::metadata(p)?)?;
    let mut cursor = 0u64;
    let mut buf = vec![0; 256 * 1024];
    let mut req = [0u8; 24];
    req[16..24].copy_from_slice(&i64::MAX.to_le_bytes());
    loop {
        req[..8].copy_from_slice(&cursor.to_le_bytes());
        let n = match ioctl(&f, FSCTL_ENUM_USN_DATA, &req, &mut buf) {
            Ok(n) => n,
            Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) => break,
            Err(e) => return Err(e.into()),
        };
        ensure!(n >= 8 && u64at(&buf, 0) > cursor, "Invalid MFT cursor");
        cursor = u64at(&buf, 0);
        records(&buf[8..n], |r| {
            if r.attr & 16 == 0 || r.attr & 1024 != 0 {
                return Ok(());
            }
            let Ok(dir) = directory(&f, r.frn) else {
                return Ok(());
            };
            if index::excluded(c, &dir) || !index::within(&dir, p) {
                return Ok(());
            }
            let Some(id) = ensure_dir(db, c, p, &dir)? else {
                return Ok(());
            };
            let Ok(entries) = fs::read_dir(&dir) else {
                return Ok(());
            };
            db.execute(
                "INSERT OR IGNORE INTO refs VALUES(?,?,?)",
                params![root, r.frn as i64, id],
            )?;
            // Enumerating names in their parent also covers hard links and supplies metadata absent from USN.
            for e in entries.flatten() {
                let child = e.path();
                if !index::excluded(c, &child)
                    && let Ok(m) = e.metadata()
                {
                    index::entry(db, c, &child, id, &e.file_name(), &m)?;
                }
            }
            Ok(())
        })?;
    }
    db.execute(
        "INSERT INTO volume VALUES(?,?,?,?,?)",
        params![root, j.serial, j.id, j.next, volume_guid(p)],
    )?;
    replay(db, c, p, &f, root)?;
    Ok(Some(db.query_row("WITH RECURSIVE tree(id) AS (VALUES(?) UNION ALL SELECT f.id FROM files f JOIN tree t ON f.parent=t.id) SELECT count(*) FROM tree",[root],|r|r.get(0))?))
}
fn volume_guid(p: &Path) -> String {
    let mut buf = [0u16; 128];
    // Windows writes a NUL-terminated volume GUID into the fixed buffer.
    if unsafe {
        GetVolumeNameForVolumeMountPointW(
            crate::tray::wide(p).as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    } == 0
    {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..buf.iter().position(|v| *v == 0).unwrap_or(buf.len())])
}
fn valid_cursor(serial: i64, id: i64, next: i64, j: &Journal) -> bool {
    serial == j.serial && id == j.id && next >= j.first && next <= j.next
}
fn replay(db: &Connection, c: &Config, p: &Path, f: &File, root: i64) -> Result<()> {
    let (serial, id, mut cursor): (i64, i64, i64) = db.query_row(
        "SELECT serial,journal,next FROM volume WHERE root=?",
        [root],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let j = journal(f)?;
    let guid: String =
        db.query_row("SELECT guid FROM volume WHERE root=?", [root], |r| r.get(0))?;
    ensure!(
        guid == volume_guid(p) && valid_cursor(serial, id, cursor, &j),
        "NTFS journal gap"
    );
    let mut buf = vec![0u8; 256 * 1024];
    while cursor < j.next {
        let mut req = [0u8; 40];
        req[..8].copy_from_slice(&cursor.to_le_bytes());
        req[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        req[32..].copy_from_slice(&id.to_le_bytes());
        let n = ioctl(f, FSCTL_READ_USN_JOURNAL, &req, &mut buf)?;
        ensure!(
            n >= 8 && u64at(&buf, 0) as i64 > cursor,
            "USN cursor stalled"
        );
        records(&buf[8..n], |r| {
            let dir_id: Option<i64> = db
                .query_row(
                    "SELECT id FROM refs WHERE root=? AND frn=?",
                    params![root, r.parent as i64],
                    |r| r.get(0),
                )
                .optional()?;
            let parent = match dir_id {
                Some(i) => index::path(db, i)?,
                None => match directory(f, r.parent) {
                    Ok(d) => d,
                    Err(_) => return Ok(()),
                },
            };
            if !index::within(&parent, p) || Path::new(&r.name).file_name() != Some(&r.name) {
                return Ok(());
            }
            let child = parent.join(&r.name);
            crate::watcher::refresh(db, c, &child)?;
            if r.attr & 16 != 0
                && let Some(i) = index::find(db, c, &child)?
            {
                db.execute(
                    "INSERT OR REPLACE INTO refs VALUES(?,?,?)",
                    params![root, r.frn as i64, i],
                )?;
            }
            if r.reason & USN_REASON_HARD_LINK_CHANGE != 0 {
                refresh_links(db, c, p, &child)?;
            }
            Ok(())
        })?;
        cursor = u64at(&buf, 0) as i64;
    }
    db.execute(
        "UPDATE volume SET next=? WHERE root=?",
        params![cursor, root],
    )?;
    Ok(())
}
fn refresh_links(db: &Connection, c: &Config, root: &Path, child: &Path) -> Result<()> {
    // Re-query existing hard-link names. Deleted edges are removed by the directory watcher.
    let mut buf = vec![0u16; 32768];
    let mut n = buf.len() as u32;
    let handle = unsafe {
        FindFirstFileNameW(
            crate::tray::wide(child).as_ptr(),
            0,
            &mut n,
            buf.as_mut_ptr(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Ok(());
    }
    let result = (|| -> Result<()> {
        loop {
            let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
            let name = OsString::from_wide(&buf[..end]);
            let full = root.join(name);
            if index::within(&full, root) {
                crate::watcher::refresh(db, c, &full)?;
            }
            n = buf.len() as u32;
            if unsafe { FindNextFileNameW(handle, &mut n, buf.as_mut_ptr()) } == 0 {
                break;
            }
        }
        Ok(())
    })();
    unsafe {
        FindClose(handle);
    }
    result
}
pub fn catch_up(db: &Connection, c: &Config, p: &Path) -> Result<bool> {
    let Some(root) = index::find(db, c, p)? else {
        return Ok(false);
    };
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM volume WHERE root=?)",
        [root],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(false);
    }
    let letter = p.to_string_lossy().as_bytes()[0].to_ascii_uppercase();
    let f = VOLUMES
        .with(|v| v.borrow().get(&letter).and_then(|f| f.try_clone().ok()))
        .or_else(|| volume(letter).ok());
    let Some(f) = f else {
        if !service::available() {
            return Ok(false);
        }
        let (serial, id, next, guid): (i64, i64, i64, String) = db.query_row(
            "SELECT serial,journal,next,guid FROM volume WHERE root=?",
            [root],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        ensure!(volume_guid(p) == guid, "Volume changed");
        service::changes(db, c, p, root, (serial, id, next))?;
        return Ok(true);
    };
    replay(db, c, p, &f, root)?;
    Ok(true)
}
pub fn restricted_helper() -> Result<()> {
    // Only constant local device paths are opened while elevated. No settings, IPC paths or DLL paths are accepted here.
    let mut token = ptr::null_mut();
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut kind = 0i32;
        let mut used = 0;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenElevationType,
            (&mut kind as *mut i32).cast(),
            4,
            &mut used,
        ) == 0
            || kind != TokenElevationTypeFull
        {
            bail!("Elevated split-token account required")
        }
        let mut linked: TOKEN_LINKED_TOKEN = std::mem::zeroed();
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenLinkedToken,
            (&mut linked as *mut TOKEN_LINKED_TOKEN).cast(),
            size_of::<TOKEN_LINKED_TOKEN>() as u32,
            &mut used,
        ) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let linked = OwnedHandle::from_raw_handle(linked.LinkedToken);
        VOLUMES.with(|v| {
            for ch in b'A'..=b'Z' {
                if let Ok(f) = volume(ch) {
                    v.borrow_mut().insert(ch, f);
                }
            }
        });
        if ImpersonateLoggedOnUser(linked.as_raw_handle()) == 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}
