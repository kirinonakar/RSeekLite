use crate::{
    index,
    search::{self, Options},
};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, mem::size_of, sync::Arc, time::Instant};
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
pub fn run(n: u64) -> Result<()> {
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
    index::finish(&tx, true)?;
    tx.commit()?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(db);
    println!(
        "{}",
        json!({"stage":"build","records":n,"synthetic":true,"seconds":start.elapsed().as_secs_f64(),"index_bytes":fs::metadata(&dbpath)?.len(),"process":memory()})
    );

    // A fresh file populated with unbuffered I/O gives a cold-file-cache trial without purging the machine's standby list.
    let cold = dir.path().join("cold.db");
    let copied = unsafe {
        windows_sys::Win32::Storage::FileSystem::CopyFileExW(
            crate::tray::wide(&dbpath).as_ptr(),
            crate::tray::wide(&cold).as_ptr(),
            None,
            std::ptr::null(),
            std::ptr::null_mut(),
            0x1000,
        )
    };
    ensure!(
        copied != 0,
        "Unbuffered benchmark copy failed: {}",
        std::io::Error::last_os_error()
    );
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
