use super::Cancellation;
use crate::config::{DOCUMENT_CACHE_FILE, home};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, TransactionBehavior, params};
use std::{fs::File, os::windows::io::AsRawHandle, path::Path, time::Duration};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx,
};

const PAGE_BYTES: usize = 4096;
const LIMIT_BYTES: usize = 200 * 1024 * 1024;

pub(super) struct Cache {
    db: Connection,
    max_pages: usize,
}

impl Cache {
    pub(super) fn open() -> Result<Self> {
        let home = home()?;
        std::fs::create_dir_all(&home)?;
        Self::open_at(&home.join(DOCUMENT_CACHE_FILE), LIMIT_BYTES)
    }

    fn open_at(path: &Path, limit: usize) -> Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(Duration::from_millis(150))?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA cache_size=-1024;")?;
        let vacuum: u32 = db.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
        if vacuum != 1 {
            // Assigning auto_vacuum on an existing database can write its header.
            db.execute_batch("PRAGMA page_size=4096; PRAGMA auto_vacuum=FULL;")?;
        }
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS documents (
                id INTEGER PRIMARY KEY,
                path BLOB NOT NULL UNIQUE,
                stamp BLOB NOT NULL,
                body BLOB NOT NULL
             );",
        )?;
        let max_pages = limit / PAGE_BYTES;
        let actual_limit =
            db.query_row(&format!("PRAGMA max_page_count={max_pages}"), [], |r| {
                r.get::<_, usize>(0)
            })?;
        ensure!(
            actual_limit == max_pages,
            "Document cache exceeds its size limit"
        );
        Ok(Self { db, max_pages })
    }

    pub(super) fn lookup(
        &self,
        path: &[u8],
        stamp: &[u8],
        cancel: &Cancellation<'_>,
        mut matches: impl FnMut(&[u8]) -> bool,
    ) -> Result<Option<bool>> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT body FROM documents WHERE path=?1 AND stamp=?2")?;
        let mut rows = stmt.query(params![path, stamp])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let mut body = row.get_ref(0)?.as_blob()?;
        while !body.is_empty() {
            cancel.check()?;
            let (len, rest) = body
                .split_first_chunk::<4>()
                .context("Truncated cache entry")?;
            let (text, rest) = rest
                .split_at_checked(u32::from_le_bytes(*len) as usize)
                .context("Truncated cached text")?;
            if matches(text) {
                return Ok(Some(true));
            }
            body = rest;
        }
        Ok(Some(false))
    }

    pub(super) fn body_limit(&self) -> usize {
        self.max_pages * PAGE_BYTES
    }

    pub(super) fn save(&mut self, path: &[u8], stamp: &[u8], body: &[u8]) -> Result<()> {
        // Leave room for the row, its path index, and the auto-vacuum pointer map.
        let pages = (body.len() + 2 * path.len()).div_ceil(PAGE_BYTES - 4);
        let needed = pages + pages.div_ceil(PAGE_BYTES / 5) + 12;
        if needed > self.max_pages.saturating_sub(3) {
            return Ok(());
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM documents WHERE path=?1", [path])?;
        loop {
            let used: usize = tx.pragma_query_value(None, "page_count", |r| r.get(0))?;
            let unused: usize = tx.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
            let free = self.max_pages - used + unused;
            if free >= needed {
                break;
            }
            let mut stmt =
                tx.prepare("SELECT id, length(body), length(path) FROM documents ORDER BY id")?;
            let mut rows = stmt.query([])?;
            let mut released = 0;
            let mut oldest = None;
            while released < needed - free
                && let Some(row) = rows.next()?
            {
                oldest = Some(row.get::<_, i64>(0)?);
                let body_bytes = row.get::<_, usize>(1)?;
                let path_bytes = row.get::<_, usize>(2)?;
                released += ((body_bytes + 2 * path_bytes) / PAGE_BYTES).max(1);
            }
            let oldest = oldest.context("Insufficient document cache space")?;
            drop(rows);
            drop(stmt);
            tx.execute("DELETE FROM documents WHERE id<=?1", [oldest])?;
        }
        tx.execute(
            "INSERT INTO documents(path, stamp, body) VALUES (?1, ?2, ?3)",
            params![path, stamp, body],
        )?;
        tx.commit()?;
        Ok(())
    }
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
    fn cache_evicts_old_entries_within_the_database_limit() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("cache.db");
        let limit = 256 * 1024;
        let mut cache = Cache::open_at(&path, limit).unwrap();
        let text = vec![b'x'; 28 * 1024];
        let mut body = (text.len() as u32).to_le_bytes().to_vec();
        body.extend_from_slice(&text);
        for key in 0..16 {
            cache.save(&[key], b"stamp", &body).unwrap();
            assert!(path.metadata().unwrap().len() <= limit as u64);
        }
        drop(cache);

        let cache = Cache::open_at(&path, limit).unwrap();
        let unset = AtomicBool::new(false);
        let cancel = Cancellation {
            request: &unset,
            finished: &unset,
        };
        let lookup = |key| {
            cache
                .lookup(&[key], b"stamp", &cancel, |bytes| bytes == text)
                .unwrap()
        };
        assert_eq!(lookup(0), None);
        assert_eq!(lookup(14), Some(true));
        assert_eq!(lookup(15), Some(true));
    }
}
