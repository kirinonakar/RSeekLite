use crate::{
    config::Config,
    index,
    search::{self, Options},
    search_cache,
};
use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, mem::size_of, path::Path, sync::Arc, time::Instant};
use windows_sys::Win32::Storage::FileSystem::{COPY_FILE_NO_BUFFERING, CopyFileExW};
use windows_sys::Win32::System::{ProcessStatus::*, Threading::*};
pub fn memory() -> Value {
    unsafe {
        let mut m = PROCESS_MEMORY_COUNTERS_EX2::default();
        let size = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        if GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut m as *mut PROCESS_MEMORY_COUNTERS_EX2).cast(),
            size,
        ) == 0
        {
            return Value::Null;
        }
        let mut io = IO_COUNTERS::default();
        GetProcessIoCounters(GetCurrentProcess(), &mut io);
        let mut p = PERFORMANCE_INFORMATION::default();
        GetPerformanceInfo(&mut p, size_of::<PERFORMANCE_INFORMATION>() as u32);
        json!({"private_bytes":m.PrivateUsage,"private_working_set":m.PrivateWorkingSetSize,"working_set":m.WorkingSetSize,"peak_working_set":m.PeakWorkingSetSize,"peak_commit":m.PeakPagefileUsage,"read_bytes":io.ReadTransferCount,"written_bytes":io.WriteTransferCount,"system_cache_bytes":p.SystemCache*p.PageSize})
    }
}
pub fn run(n: u64, mmap: bool) -> Result<()> {
    ensure!((1..=50_000_000).contains(&n), "Use 1 to 50 million records");
    let dir = tempfile::tempdir()?;
    let dbpath = dir.path().join("bench.db");
    let start = Instant::now();
    let mut db = Connection::open(&dbpath)?;
    db.execute_batch("PRAGMA cache_size=-8192;PRAGMA temp_store=FILE")?;
    index::schema(&db)?;
    let tx = db.transaction()?;
    let root = index::put(&tx, 0, r"C:\Corpus".as_ref(), 16, None, None, None)?;
    for i in 0..n {
        let name = if i % 491 == 0 {
            format!("report-{i:08}.pdf")
        } else if i % 7 == 0 {
            format!("자료-{i:08}.txt")
        } else {
            format!("photo-{i:08}.jpg")
        };
        index::put(
            &tx,
            root,
            name.as_ref(),
            32,
            Some((i % 131072) as i64),
            Some(1700000000 + i as i64),
            None,
        )?;
    }
    index::finish(&tx, !mmap)?;
    if mmap {
        index::enable_search_changes(&tx)?;
    }
    tx.commit()?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(db);
    println!(
        "{}",
        json!({"stage":"build","records":n,"synthetic":true,"seconds":start.elapsed().as_secs_f64(),"index_bytes":fs::metadata(&dbpath)?.len(),"process":memory()})
    );

    let cold = dir.path().join("cold.db");
    if mmap {
        return mapped_search(&dbpath, &cold, n);
    }
    unbuffered_copy(&dbpath, &cold)?;
    for q in [
        "report",
        "7",
        "07",
        "photo-0001",
        "ext:pdf",
        "path:Corpus",
        "^report-.*pdf$",
        "",
    ] {
        let db = Connection::open_with_flags(&cold, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.execute_batch(
            "PRAGMA cache_size=-8192; PRAGMA mmap_size=268435456;PRAGMA temp_store=FILE",
        )?;
        let opt = Options {
            regex: q.starts_with('^'),
            sort: if q.is_empty() { "size" } else { "name" }.into(),
            ..Default::default()
        };
        for pass in [
            if q == "report" {
                "cold_unbuffered_clone"
            } else {
                "reopened_os_cache_uncontrolled"
            },
            "warm",
        ] {
            let start = Instant::now();
            let plan = search::plan(&db, q, &opt, None)?;
            let mut first = None;
            let (count, _, _, _) = search::stream(&db, &plan, Arc::default(), |_| {
                if first.is_none() {
                    first = Some(start.elapsed().as_secs_f64() * 1000.)
                }
                Ok(())
            })?;
            println!(
                "{}",
                json!({"stage":"search","records":n,"query":q,"cache":pass,"results":count,"first_id_ms":first,"complete_ms":start.elapsed().as_secs_f64()*1000.,"process":memory()})
            );
        }
    }
    Ok(())
}

fn unbuffered_copy(source: &Path, dest: &Path) -> Result<()> {
    // A fresh copy gives a cold-file-cache trial without clearing the machine's standby list.
    let copied = unsafe {
        CopyFileExW(
            crate::tray::wide(source).as_ptr(),
            crate::tray::wide(dest).as_ptr(),
            None,
            std::ptr::null(),
            std::ptr::null_mut(),
            COPY_FILE_NO_BUFFERING,
        )
    };
    ensure!(
        copied != 0,
        "Unbuffered benchmark copy failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn mapped_search(source: &Path, cold: &Path, records: u64) -> Result<()> {
    let fixture = source.parent().context("Missing benchmark directory")?;
    let config = Config {
        app_home: fixture.to_owned(),
        index_store: fixture.to_owned(),
        ..Default::default()
    };
    let revision = {
        let db = index::reader_at(&config, source)?;
        index::search_revision(&db)?.context("Missing benchmark revision")?
    };
    let started = Instant::now();
    search_cache::prepare(&config, source.to_owned()).context("Preparing mmap benchmark index")?;
    let mapping = search_cache::saved_mapping_path(source, revision);
    println!(
        "{}",
        json!({"stage":"mmap_build","records":records,"index_bytes":mapping.metadata()?.len(),
               "seconds":started.elapsed().as_secs_f64(),"process":memory()})
    );
    unbuffered_copy(source, cold)?;
    unbuffered_copy(&mapping, &search_cache::saved_mapping_path(cold, revision))?;
    let cache = search_cache::Cache::new(cold.to_owned());
    let opt = Options::default();
    let query = "report";
    let parsed = search_cache::Names::query(query, &opt).context("Invalid mmap benchmark query")?;
    let cancel = Default::default();
    for pass in ["cold_unbuffered_clone", "warm_mapping"] {
        let start = Instant::now();
        let db = index::reader_at(&config, cold)?;
        db.execute_batch("BEGIN")?;
        let mapping_start = Instant::now();
        let view = cache
            .saved_view(&db, &config)
            .context("Could not open benchmark mapping")?;
        let mapping_ms = mapping_start.elapsed().as_secs_f64() * 1000.;
        let mut count = 0;
        let mut first = None;
        ensure!(
            view.stream(&db, &parsed, &opt, &cancel, 48, None, |_| {
                first.get_or_insert_with(|| start.elapsed().as_secs_f64() * 1000.);
                count += 1;
                Ok(())
            })?,
            "Benchmark query fell back to SQLite"
        );
        ensure!(
            count == records.div_ceil(491),
            "Unexpected mmap benchmark result count"
        );
        println!(
            "{}",
            json!({"stage":"mmap_search","records":records,"query":query,"cache":pass,"results":count,
                   "mapping_ms":mapping_ms,"first_id_ms":first,"complete_ms":start.elapsed().as_secs_f64()*1000.,
                   "process":memory()})
        );
    }
    Ok(())
}
