use super::SortRequest;
use crate::ui::results::{PAGE, PageData};
use crate::{config, search, shell};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use std::{
    collections::HashMap,
    fs::File,
    hash::{Hash, Hasher},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    os::windows::fs::FileExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(in crate::ui) struct ResultSpool {
    pub(super) file: File,
    pub(super) temp: tempfile::NamedTempFile,
}
impl ResultSpool {
    pub(super) fn new(scratch: &Path) -> Result<Self> {
        let temp = config::temp_file(scratch)?;
        // Windows positional reads can move the file cursor. Reopen for an independent cursor.
        let file = temp.reopen()?;
        Ok(Self { file, temp })
    }

    fn reverse(
        &self,
        mut remaining: usize,
        cancel: &AtomicBool,
        mut emit: impl FnMut(i64) -> Result<()>,
    ) -> Result<()> {
        let mut input = self.temp.reopen()?;
        let mut block = [0; 8192];
        while remaining > 0 {
            ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
            let items = remaining.min(block.len() / 8);
            remaining -= items;
            input.seek(SeekFrom::Start(remaining as u64 * 8))?;
            let bytes = &mut block[..items * 8];
            input.read_exact(bytes)?;
            for id in bytes.as_chunks::<8>().0.iter().rev() {
                emit(i64::from_le_bytes(*id))?;
            }
        }
        Ok(())
    }
}

pub(super) fn id_at(file: &File, i: usize) -> Result<i64> {
    let mut bytes = [0; 8];
    read_result_bytes(file, i, &mut bytes)?;
    Ok(i64::from_le_bytes(bytes))
}

fn read_result_bytes(file: &File, start: usize, bytes: &mut [u8]) -> Result<()> {
    let mut pos = 0;
    while pos < bytes.len() {
        let n = file.seek_read(&mut bytes[pos..], (start as u64) * 8 + pos as u64)?;
        ensure!(n > 0, "Incomplete result page");
        pos += n;
    }
    Ok(())
}

pub(super) struct Icons {
    pub(super) map: HashMap<(String, bool), Option<Arc<Vec<u8>>>>,
    pub(super) limit: usize,
}
pub(super) fn load_page(
    db: &Connection,
    file: &File,
    start: usize,
    n: usize,
    icons: &mut Icons,
) -> Result<Vec<PageData>> {
    let count = n.saturating_sub(start).min(PAGE);
    let mut data = Vec::with_capacity(count);
    let mut bytes = [0; PAGE * 8];
    let bytes = &mut bytes[..count * 8];
    read_result_bytes(file, start, bytes)?;
    let mut parents = HashMap::new();
    for &encoded in bytes.as_chunks::<8>().0 {
        let hit = search::page_hit(db, i64::from_le_bytes(encoded), &mut parents)?;
        let key = (
            hit.path
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase(),
            hit.directory,
        );
        if icons.map.len() >= icons.limit && !icons.map.contains_key(&key) {
            icons.map.clear();
        }
        let pixels = icons
            .map
            .entry(key.clone())
            .or_insert_with(|| shell::icon(&key.0, key.1).map(Arc::new))
            .clone();
        data.push(PageData { hit, pixels });
    }
    Ok(data)
}

pub(super) struct SortedResults {
    pub(super) spool: ResultSpool,
    pub(super) fingerprint: u64,
    pub(super) pages: Vec<(usize, Vec<PageData>)>,
}

pub(super) fn sort_results(
    db: &Connection,
    spool: &ResultSpool,
    n: usize,
    request: &SortRequest,
    ids_loaded: &mut bool,
    icons: &mut Icons,
    reverse: bool,
) -> Result<SortedResults> {
    if !reverse && !*ids_loaded {
        db.execute_batch(
            "DROP TABLE IF EXISTS temp.result_ids; CREATE TEMP TABLE result_ids (id INTEGER NOT NULL);",
        )?;
        let mut insert = db.prepare("INSERT INTO result_ids (id) VALUES (?1)")?;
        let mut input = BufReader::new(spool.temp.reopen()?);
        for _ in 0..n {
            ensure!(!request.cancel.load(Ordering::Relaxed), "Cancelled");
            let mut bytes = [0; 8];
            input.read_exact(&mut bytes)?;
            insert.execute([i64::from_le_bytes(bytes)])?;
        }
        *ids_loaded = true;
    }

    ensure!(!request.cancel.load(Ordering::Relaxed), "Cancelled");
    let scratch = spool
        .temp
        .path()
        .parent()
        .context("No result spool directory")?;
    let sorted = ResultSpool::new(scratch)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut out = BufWriter::new(sorted.temp.as_file());
    let emit = |id: i64| {
        id.hash(&mut hasher);
        out.write_all(&id.to_le_bytes())?;
        Ok(())
    };
    if reverse {
        spool.reverse(n, &request.cancel, emit)?;
    } else {
        let cancel = request.cancel.clone();
        db.progress_handler(1024, Some(move || cancel.load(Ordering::Relaxed)));
        search::order_results(db, request.order.column, request.order.descending, emit)?;
    }
    out.flush()?;
    drop(out);
    let pages = (0..n.min(request.visible_rows.max(PAGE)))
        .step_by(PAGE)
        .map(|start| Ok((start, load_page(db, &sorted.file, start, n, icons)?)))
        .collect::<Result<_>>()?;
    Ok(SortedResults {
        spool: sorted,
        fingerprint: hasher.finish(),
        pages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        index,
        search::Options,
        ui::{results::Rows, worker::SortOrder},
    };
    use slint::Model;

    #[test]
    fn reading_result_pages_does_not_move_the_writer() {
        let spool = tempfile::NamedTempFile::new().unwrap();
        let reader = spool.reopen().unwrap();
        let mut writer = BufWriter::new(spool.as_file());
        for row in 0..PAGE * 8 {
            writer.write_all(&(row as i64).to_le_bytes()).unwrap();
            if row % PAGE == PAGE - 1 {
                writer.flush().unwrap();
                assert_eq!(id_at(&reader, 0).unwrap(), 0);
                assert_eq!(id_at(&reader, row / 2).unwrap(), (row / 2) as i64);
            }
        }
        for row in 0..PAGE * 8 {
            assert_eq!(id_at(&reader, row).unwrap(), row as i64);
        }
        let mut bytes = [0; PAGE * 8];
        read_result_bytes(&reader, PAGE + 3, &mut bytes).unwrap();
        let ids: Vec<_> = bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|&id| i64::from_le_bytes(id))
            .collect();
        assert_eq!(
            ids,
            (PAGE as i64 + 3..2 * PAGE as i64 + 3).collect::<Vec<_>>()
        );
    }

    #[test]
    fn sorting_replaces_loaded_pages_with_the_same_matches() {
        use std::ffi::OsStr;

        let scratch = tempfile::tempdir().unwrap();
        let index_path = scratch.path().join("index.db");
        let db = Connection::open(&index_path).unwrap();
        index::schema(&db).unwrap();
        let roots = ["C:\\Batch A", "C:\\Batch B"]
            .map(|name| index::upsert(&db, 0, OsStr::new(name), 16, None, None, None).unwrap());
        db.execute_batch("BEGIN").unwrap();
        for i in 0..1100 {
            index::upsert(
                &db,
                roots[i % 2],
                OsStr::new(&format!("hit-{i:04}.txt")),
                0,
                (i % 17 != 0).then_some(i as i64 / 2),
                Some(1100 - i as i64),
                None,
            )
            .unwrap();
        }
        index::upsert(
            &db,
            roots[0],
            OsStr::new("unmatched.md"),
            0,
            None,
            None,
            None,
        )
        .unwrap();
        db.execute_batch("COMMIT").unwrap();
        drop(db);
        let db =
            Connection::open_with_flags(&index_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        db.execute_batch("PRAGMA temp_store=FILE; BEGIN").unwrap();
        let matches = |sort: &str, desc| {
            let opt = Options {
                sort: sort.into(),
                desc,
                ..Default::default()
            };
            let plan = search::plan(&db, "ext:txt", &opt, None).unwrap();
            let mut ids = Vec::new();
            search::stream(&db, &plan, Default::default(), |id| {
                ids.push(id);
                Ok(())
            })
            .unwrap();
            ids
        };
        let initial = matches("name", false);
        let mut spool = ResultSpool::new(scratch.path()).unwrap();
        let mut out = BufWriter::new(spool.temp.as_file());
        for id in &initial {
            out.write_all(&id.to_le_bytes()).unwrap();
        }
        out.flush().unwrap();
        drop(out);
        let rows = Rows::new();
        let n = initial.len();
        rows.size(n);
        let mut icons = Icons {
            map: HashMap::from([(("txt".into(), false), None)]),
            limit: 1,
        };
        rows.page(0, load_page(&db, &spool.file, 0, n, &mut icons).unwrap());
        assert_eq!(rows.selected(0).unwrap().id, initial[0]);
        let mut ids_loaded = false;
        for (column, descending, reverse) in [
            ("name", true, true),
            ("path", false, false),
            ("size", true, false),
            ("size", false, true),
            ("date", true, false),
        ] {
            let expected = matches(column, descending);
            let request = SortRequest {
                order: SortOrder { column, descending },
                visible_rows: PAGE + 1,
                cancel: Default::default(),
            };
            let sorted = sort_results(
                &db,
                &spool,
                n,
                &request,
                &mut ids_loaded,
                &mut icons,
                reverse,
            )
            .unwrap();
            assert!(!db.is_autocommit());
            for (i, id) in expected.iter().enumerate() {
                assert_eq!(id_at(&sorted.spool.file, i).unwrap(), *id);
            }
            rows.replace_results(n, Some(sorted.fingerprint), sorted.pages);
            assert_eq!(rows.row_count(), n);
            assert_eq!(rows.selected(0).unwrap().id, expected[0]);
            assert_eq!(rows.selected(PAGE).unwrap().id, expected[PAGE]);
            spool = sorted.spool;
        }
    }
}
