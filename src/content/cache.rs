use super::Cancellation;
use crate::config::{DOCUMENT_CACHE_FILE, home};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};
use std::{
    fs::File,
    io::Read,
    os::windows::io::AsRawHandle,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx,
};

const PAGE_BYTES: usize = 4096;
const BODY_LIMIT_BYTES: usize = 8 * 1024 * 1024;
const BATCH_DOCUMENTS: usize = 32;
const BATCH_BYTES: usize = 1024 * 1024;
// The marker cannot be a legacy entry's initial text length under BODY_LIMIT_BYTES.
const ZSTD_BODY: &[u8; 4] = b"RSZ1";

pub(super) struct Cache {
    db: Connection,
    max_pages: usize,
    pending: Vec<Entry>,
    pending_bytes: usize,
}

struct Entry {
    path: Vec<u8>,
    stamp: [u8; 48],
    body: Vec<u8>,
    needed_pages: usize,
}

impl Drop for Cache {
    fn drop(&mut self) {
        // A scanner can stop early or finish with a partial batch.
        let _ = self.flush();
    }
}

impl Cache {
    pub(super) fn open(limit_mib: u32) -> Result<Self> {
        let home = home()?;
        std::fs::create_dir_all(&home)?;
        Self::open_at(
            &home.join(DOCUMENT_CACHE_FILE),
            limit_mib as usize * (1 << 20),
        )
    }

    fn open_at(path: &Path, limit: usize) -> Result<Self> {
        let mut db = Connection::open(path)?;
        let max_pages = limit / PAGE_BYTES;
        db.busy_timeout(Duration::from_millis(150))?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA cache_size=-1024;")?;
        let vacuum: u32 = db.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
        if vacuum != 1 {
            // Assigning auto_vacuum on an existing database can write its header.
            db.execute_batch("PRAGMA page_size=4096; PRAGMA auto_vacuum=FULL;")?;
        }
        let has_access_time = |db: &Connection| {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('documents') WHERE name='touched')",
                [],
                |row| row.get::<_, bool>(0),
            )
        };
        if !has_access_time(&db)? {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS documents (
                    id INTEGER PRIMARY KEY,
                    path BLOB NOT NULL UNIQUE,
                    stamp BLOB NOT NULL,
                    body BLOB NOT NULL,
                    touched INTEGER NOT NULL DEFAULT 0
                 );",
            )?;
            if !has_access_time(&tx)? {
                tx.execute_batch(
                    "ALTER TABLE documents ADD COLUMN touched INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS documents_by_access ON documents(touched);",
            )?;
            tx.commit()?;
        }
        if page_count(&db)? > max_pages {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            loop {
                let excess = used_pages(&tx)?.saturating_sub(max_pages);
                if excess == 0 {
                    break;
                }
                evict(&tx, excess)?;
            }
            tx.commit()?;
            if page_count(&db)? > max_pages {
                // Legacy databases may have free pages without full auto-vacuum.
                db.execute_batch("VACUUM")?;
            }
        }
        let actual_limit =
            db.query_row(&format!("PRAGMA max_page_count={max_pages}"), [], |r| {
                r.get::<_, usize>(0)
            })?;
        ensure!(
            actual_limit == max_pages,
            "Document cache exceeds its size limit"
        );
        Ok(Self {
            db,
            max_pages,
            pending: Vec::new(),
            pending_bytes: 0,
        })
    }

    pub(super) fn lookup(
        &self,
        path: &[u8],
        stamp: &[u8],
        cancel: &Cancellation<'_>,
        mut matches: impl FnMut(&[u8]) -> bool,
    ) -> Result<Option<bool>> {
        if let Some(entry) = self
            .pending
            .iter()
            .rev()
            .find(|entry| entry.path == path && entry.stamp == stamp)
        {
            return self
                .lookup_compressed(&entry.body[ZSTD_BODY.len()..], cancel, matches)
                .map(Some);
        }
        let mut stmt = self
            .db
            .prepare_cached("SELECT id, touched, body FROM documents WHERE path=?1 AND stamp=?2")?;
        let mut rows = stmt.query(params![path, stamp])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let id: i64 = row.get(0)?;
        let touched: i64 = row.get(1)?;
        let body = row.get_ref(2)?.as_blob()?;
        let (matched, migrated) = if let Some(compressed) = body.strip_prefix(ZSTD_BODY) {
            (self.lookup_compressed(compressed, cancel, matches)?, None)
        } else {
            (match_legacy(body, cancel, &mut matches)?, pack(body).ok())
        };
        drop(rows);
        drop(stmt);
        if let Some(body) = migrated {
            // Stamp and format guard concurrent refreshes of the same cache row.
            let _ = self.db.execute(
                "UPDATE documents SET body=?1 WHERE path=?2 AND stamp=?3 AND substr(body,1,4)!=?4",
                params![body, path, stamp, &ZSTD_BODY[..]],
            );
        }
        let now = access_bucket();
        if touched < now {
            let _ = self
                .db
                .prepare_cached(
                    "UPDATE documents SET touched=?1
                 WHERE id=?2 AND path=?3 AND stamp=?4 AND touched<?1",
                )
                .and_then(|mut stmt| stmt.execute(params![now, id, path, stamp]));
        }
        Ok(Some(matched))
    }

    fn lookup_compressed(
        &self,
        compressed: &[u8],
        cancel: &Cancellation<'_>,
        mut matches: impl FnMut(&[u8]) -> bool,
    ) -> Result<bool> {
        let (size, frame) = compressed
            .split_first_chunk::<4>()
            .context("Truncated compressed cache header")?;
        let mut remaining = u32::from_le_bytes(*size) as usize;
        ensure!(
            remaining <= self.body_limit(),
            "Oversized decompressed cache entry"
        );
        let mut reader = zstd::stream::read::Decoder::with_buffer(frame)?;
        let mut text = Vec::new();
        while remaining > 0 {
            cancel.check()?;
            ensure!(remaining >= 4, "Truncated cache entry");
            let mut len = [0; 4];
            reader.read_exact(&mut len)?;
            let len = u32::from_le_bytes(len) as usize;
            ensure!(len <= remaining - 4, "Truncated cached text");
            text.resize(len, 0);
            for block in text.chunks_mut(64 * 1024) {
                cancel.check()?;
                reader.read_exact(block)?;
            }
            if matches(&text) {
                return Ok(true);
            }
            remaining -= len + 4;
        }
        ensure!(reader.read(&mut [0])? == 0, "Unexpected cache data");
        Ok(false)
    }

    pub(super) fn body_limit(&self) -> usize {
        (self.max_pages * PAGE_BYTES).min(BODY_LIMIT_BYTES)
    }

    pub(super) fn save(&mut self, path: Vec<u8>, stamp: [u8; 48], body: &[u8]) -> Result<()> {
        if body.len() > self.body_limit() {
            return Ok(());
        }
        let body = pack(body)?;
        // Leave room for the row, its path index, and the auto-vacuum pointer map.
        let pages = (body.len() + 2 * path.len()).div_ceil(PAGE_BYTES - 4);
        let needed = pages + pages.div_ceil(PAGE_BYTES / 5) + 12;
        if needed > self.max_pages.saturating_sub(3) {
            return Ok(());
        }
        if self.pending.len() >= BATCH_DOCUMENTS || self.pending_bytes + body.len() > BATCH_BYTES {
            self.flush()?;
        }
        self.pending_bytes += body.len();
        self.pending.push(Entry {
            path,
            stamp,
            body,
            needed_pages: needed,
        });
        if self.pending.len() >= BATCH_DOCUMENTS || self.pending_bytes >= BATCH_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut delete = tx.prepare_cached("DELETE FROM documents WHERE path=?1")?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO documents(path, stamp, body, touched) VALUES (?1, ?2, ?3, ?4)",
            )?;
            let touched = access_bucket();
            self.pending_bytes = 0;
            // Multiple documents share one durable commit. Preserve the existing
            // space accounting as pages are reused or evicted within the batch.
            for entry in self.pending.drain(..) {
                delete.execute([entry.path.as_slice()])?;
                loop {
                    let free = self.max_pages.saturating_sub(used_pages(&tx)?);
                    if free >= entry.needed_pages {
                        break;
                    }
                    evict(&tx, entry.needed_pages - free)?;
                }
                insert.execute(params![
                    entry.path,
                    entry.stamp.as_slice(),
                    entry.body,
                    touched
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

fn page_count(db: &Connection) -> Result<usize> {
    Ok(db.pragma_query_value(None, "page_count", |r| r.get(0))?)
}

fn used_pages(db: &Connection) -> Result<usize> {
    let unused: usize = db.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
    Ok(page_count(db)? - unused)
}

fn evict(db: &Connection, pages: usize) -> Result<()> {
    let mut stmt = db.prepare_cached(
        "SELECT id, length(body), length(path) FROM documents ORDER BY touched,id",
    )?;
    let mut rows = stmt.query([])?;
    let mut released = 0;
    let mut oldest = Vec::new();
    while released < pages
        && let Some(row) = rows.next()?
    {
        oldest.push(row.get::<_, i64>(0)?);
        let body_bytes = row.get::<_, usize>(1)?;
        let path_bytes = row.get::<_, usize>(2)?;
        released += ((body_bytes + 2 * path_bytes) / PAGE_BYTES).max(1);
    }
    ensure!(!oldest.is_empty(), "Insufficient document cache space");
    drop(rows);
    let mut delete = db.prepare_cached("DELETE FROM documents WHERE id=?1")?;
    for id in oldest {
        delete.execute([id])?;
    }
    Ok(())
}

fn access_bucket() -> i64 {
    (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 600) as i64
}

fn pack(body: &[u8]) -> Result<Vec<u8>> {
    let mut output = Vec::from(&ZSTD_BODY[..]);
    output.extend_from_slice(&u32::try_from(body.len())?.to_le_bytes());
    zstd::stream::copy_encode(body, &mut output, 1)?;
    Ok(output)
}

fn match_legacy(
    mut body: &[u8],
    cancel: &Cancellation<'_>,
    mut matches: impl FnMut(&[u8]) -> bool,
) -> Result<bool> {
    while !body.is_empty() {
        cancel.check()?;
        let (len, rest) = body
            .split_first_chunk::<4>()
            .context("Truncated cache entry")?;
        let (text, rest) = rest
            .split_at_checked(u32::from_le_bytes(*len) as usize)
            .context("Truncated cached text")?;
        if matches(text) {
            return Ok(true);
        }
        body = rest;
    }
    Ok(false)
}

pub(super) fn file_stamp(file: &File) -> Option<[u8; 48]> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut times = FILE_BASIC_INFO::default();
    // Both calls fill fixed-size structs for the same open handle.
    let available = unsafe {
        GetFileInformationByHandle(file.as_raw_handle(), &mut info) != 0
            && GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&mut times as *mut FILE_BASIC_INFO).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) != 0
    };
    available.then(|| {
        let values = [
            u64::from(info.dwVolumeSerialNumber),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
            times.CreationTime as u64,
            times.LastWriteTime as u64,
            times.ChangeTime as u64,
        ];
        let mut stamp = [0; 48];
        for (slot, value) in stamp.chunks_exact_mut(8).zip(values) {
            slot.copy_from_slice(&value.to_le_bytes());
        }
        stamp
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn compressed_entries_and_legacy_cache_hits_are_readable() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("cache.db");
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "PRAGMA auto_vacuum=FULL;
             CREATE TABLE documents (
                id INTEGER PRIMARY KEY,
                path BLOB NOT NULL UNIQUE,
                stamp BLOB NOT NULL,
                body BLOB NOT NULL
             );",
        )
        .unwrap();
        let text = vec![b'x'; 16 * 1024];
        let mut body = (text.len() as u32).to_le_bytes().to_vec();
        body.extend_from_slice(&text);
        old.execute(
            "INSERT INTO documents(path,stamp,body) VALUES (?1,?2,?3)",
            params![b"legacy", &[1u8; 48][..], body],
        )
        .unwrap();
        drop(old);
        let mut cache = Cache::open_at(&path, 256 * 1024).unwrap();
        let stamp = [1; 48];
        cache.save(b"new".to_vec(), stamp, &body).unwrap();
        cache.flush().unwrap();
        let unset = AtomicBool::new(false);
        let cancel = Cancellation {
            request: &unset,
            finished: &unset,
        };
        for path in [&b"legacy"[..], &b"new"[..]] {
            assert_eq!(
                cache
                    .lookup(path, &stamp, &cancel, |bytes| bytes == text)
                    .unwrap(),
                Some(true)
            );
            assert_eq!(
                cache.lookup(path, &stamp, &cancel, |_| false).unwrap(),
                Some(false)
            );
            let stored: Vec<u8> = cache
                .db
                .query_row("SELECT body FROM documents WHERE path=?1", [path], |r| {
                    r.get(0)
                })
                .unwrap();
            assert!(stored.starts_with(ZSTD_BODY) && stored.len() < 80);
        }
    }

    #[test]
    fn full_batches_and_partial_batches_are_committed() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("cache.db");
        let mut cache = Cache::open_at(&path, 1024 * 1024).unwrap();
        let reader = Connection::open(&path).unwrap();
        let count = || {
            reader
                .query_row("SELECT count(*) FROM documents", [], |r| {
                    r.get::<_, usize>(0)
                })
                .unwrap()
        };
        let stamp = [1; 48];
        let body = b"\x04\x00\x00\x00text";
        let unset = AtomicBool::new(false);
        let cancel = Cancellation {
            request: &unset,
            finished: &unset,
        };
        cache.save(vec![0], stamp, body).unwrap();
        assert_eq!(count(), 0);
        assert_eq!(
            cache
                .lookup(&[0], &stamp, &cancel, |bytes| bytes == b"text")
                .unwrap(),
            Some(true)
        );
        for key in 1..=BATCH_DOCUMENTS {
            cache.save(vec![key as u8], stamp, body).unwrap();
        }
        assert_eq!(count(), BATCH_DOCUMENTS);
        drop(cache);
        assert_eq!(count(), BATCH_DOCUMENTS + 1);
    }

    #[test]
    fn cache_evicts_old_entries_within_the_database_limit() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("cache.db");
        let limit = 256 * 1024;
        let mut cache = Cache::open_at(&path, limit).unwrap();
        let mut entropy = 1u32;
        let text: Vec<u8> = (0..28 * 1024)
            .map(|_| {
                entropy ^= entropy << 13;
                entropy ^= entropy >> 17;
                entropy ^= entropy << 5;
                entropy as u8
            })
            .collect();
        let mut body = (text.len() as u32).to_le_bytes().to_vec();
        body.extend_from_slice(&text);
        let unset = AtomicBool::new(false);
        let cancel = Cancellation {
            request: &unset,
            finished: &unset,
        };
        let stamp = [1; 48];
        for key in 0..16 {
            cache.save(vec![key], stamp, &body).unwrap();
            cache.flush().unwrap();
            assert!(path.metadata().unwrap().len() <= limit as u64);
            // Give other inserts an older access bucket than the first hit.
            cache
                .db
                .execute("UPDATE documents SET touched=0 WHERE path=?1", [&[key][..]])
                .unwrap();
            if key == 4 {
                assert_eq!(
                    cache.lookup(&[0], &stamp, &cancel, |_| true).unwrap(),
                    Some(true)
                );
            }
        }
        drop(cache);

        let mut cache = Cache::open_at(&path, limit).unwrap();
        let lookup = |key| {
            cache
                .lookup(&[key], &stamp, &cancel, |bytes| bytes == text)
                .unwrap()
        };
        assert_eq!(lookup(0), Some(true));
        assert_eq!(lookup(1), None);
        assert_eq!(lookup(14), Some(true));
        assert_eq!(lookup(15), Some(true));
        for key in 16..32 {
            cache.save(vec![key], stamp, &body).unwrap();
        }
        cache.flush().unwrap();
        assert!(path.metadata().unwrap().len() <= limit as u64);
        assert_eq!(
            cache
                .lookup(&[31], &stamp, &cancel, |bytes| bytes == text)
                .unwrap(),
            Some(true)
        );
        drop(cache);

        let smaller = 64 * 1024;
        let cache = Cache::open_at(&path, smaller).unwrap();
        assert!(path.metadata().unwrap().len() <= smaller as u64);
        assert_eq!(cache.lookup(&[0], &stamp, &cancel, |_| true).unwrap(), None);
    }
}
