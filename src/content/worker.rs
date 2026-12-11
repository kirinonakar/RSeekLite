use super::{Cancellation, office, pdf};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Write},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command, Stdio},
    ptr,
    sync::{atomic::AtomicBool, mpsc},
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{
        DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        JobObjects::*,
        Memory::{
            QUOTA_LIMITS_HARDWS_MAX_ENABLE, QUOTA_LIMITS_HARDWS_MIN_DISABLE,
            SetProcessWorkingSetSizeEx,
        },
        Threading::*,
    },
};

pub(super) const ISOLATION_THRESHOLD: u64 = 32 << 20;
const FRAME_LIMIT: usize = 128 << 20;
const OUTPUT_LIMIT: usize = 256 << 20;
const DONE: u32 = u32::MAX;
// A format rejection is a skipped document, not a broken worker pipe.
const UNSUPPORTED: u32 = u32::MAX - 1;
const POLL: Duration = Duration::from_millis(20);

pub(super) fn isolates(ext: &str, size: u64) -> bool {
    size >= ISOLATION_THRESHOLD || matches!(ext, "doc" | "ppt" | "xls" | "hwp")
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

struct ParserSlot(OwnedHandle);

impl ParserSlot {
    fn acquire(cancel: &Cancellation<'_>) -> Result<Self> {
        let name = crate::tray::wide(r"Local\RSeekLite.DocumentParser");
        let mutex = unsafe { owned(CreateMutexW(ptr::null(), 0, name.as_ptr()))? };
        loop {
            cancel.check()?;
            match unsafe { WaitForSingleObject(mutex.as_raw_handle(), POLL.as_millis() as u32) } {
                WAIT_OBJECT_0 | WAIT_ABANDONED => return Ok(Self(mutex)),
                WAIT_TIMEOUT => {}
                _ => return Err(io::Error::last_os_error().into()),
            }
        }
    }
}

impl Drop for ParserSlot {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0.as_raw_handle()) };
    }
}

fn parser_job(pdf: bool) -> Result<OwnedHandle> {
    let job = unsafe { owned(CreateJobObjectW(ptr::null(), ptr::null()))? };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_JOB_MEMORY
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.JobMemoryLimit = if pdf { 2 << 30 } else { 768 << 20 };
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(job)
}

struct Worker {
    child: Child,
    job: OwnedHandle,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) fn matches(
    file: &File,
    ext: &str,
    pdf_lines: bool,
    cancel: &Cancellation<'_>,
    timeout: Duration,
    visit: impl FnMut(&str) -> bool,
) -> Result<bool> {
    let is_pdf = ext == "pdf";
    let limit = if is_pdf {
        pdf::FILE_LIMIT
    } else {
        office::FILE_LIMIT
    };
    ensure!(
        file.metadata()?.len() <= limit,
        "Document exceeds its file size limit"
    );
    let _slot = ParserSlot::acquire(cancel)?;
    // Queueing behind another process must not consume this file's budget.
    let cancel = cancel.with_timeout(timeout);
    let job = parser_job(is_pdf)?;
    let format = if pdf_lines { "pdf-lines" } else { ext };
    let child = Command::new(std::env::current_exe()?)
        .args(["--document-worker", format])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Launching document parser")?;
    let mut worker = Worker { child, job };
    let mut source = ptr::null_mut();
    // The child waits for this handle before reading or parsing the document.
    unsafe {
        if AssignProcessToJobObject(worker.job.as_raw_handle(), worker.child.as_raw_handle()) == 0
            || DuplicateHandle(
                GetCurrentProcess(),
                file.as_raw_handle(),
                worker.child.as_raw_handle(),
                &mut source,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            ) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        if is_pdf {
            // The job caps private commit. A separate working-set limit also
            // covers clean file-backed pages on systems that accept this quota.
            SetProcessWorkingSetSizeEx(
                worker.child.as_raw_handle(),
                256 << 10,
                384 << 20,
                QUOTA_LIMITS_HARDWS_MIN_DISABLE | QUOTA_LIMITS_HARDWS_MAX_ENABLE,
            );
        }
    }
    cancel.check()?;
    worker
        .child
        .stdin
        .take()
        .context("Missing parser input")?
        .write_all(&(source as u64).to_le_bytes())?;
    read_output(worker, cancel, visit)
}

fn read_output(
    mut worker: Worker,
    cancel: Cancellation<'_>,
    mut visit: impl FnMut(&str) -> bool,
) -> Result<bool> {
    let output = worker
        .child
        .stdout
        .take()
        .context("Missing parser output")?;
    thread::scope(|scope| {
        let (send, frames) = mpsc::sync_channel(0);
        let reader = thread::Builder::new().spawn_scoped(scope, move || {
            let mut input = BufReader::new(output);
            loop {
                let frame = read_frame(&mut input);
                let last = !matches!(frame, Ok(Some(_)));
                if send.send(frame).is_err() || last {
                    break;
                }
            }
        });
        let result = reader.map_err(anyhow::Error::from).and_then(|_| {
            loop {
                cancel.check()?;
                let frame = frames.recv_timeout(POLL);
                cancel.check()?;
                match frame {
                    Ok(Ok(Some(text))) => {
                        if visit(&text) {
                            return Ok(true);
                        }
                    }
                    Ok(Ok(None)) => return Ok(false),
                    Ok(Err(error)) => return Err(error),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => bail!("Document parser stopped"),
                }
            }
        });
        drop(frames);
        drop(worker);
        result
    })
}

fn read_frame(mut input: impl Read) -> Result<Option<String>> {
    let mut length = [0; 4];
    input
        .read_exact(&mut length)
        .context("Document parser stopped before completing")?;
    let length = u32::from_le_bytes(length);
    if length == DONE {
        return Ok(None);
    }
    ensure!(length != UNSUPPORTED, "Unsupported or malformed document");
    ensure!(
        length as usize <= FRAME_LIMIT,
        "Document text segment exceeds limit"
    );
    let mut text = vec![0; length as usize];
    input.read_exact(&mut text)?;
    Ok(Some(String::from_utf8(text)?))
}

pub(super) fn run(ext: &str) -> Result<()> {
    let pdf_lines = ext == "pdf-lines";
    ensure!(
        ext == "pdf" || pdf_lines || super::has_extension(super::OFFICE, ext),
        "Unknown document format"
    );
    let mut handle = [0; 8];
    io::stdin().lock().read_exact(&mut handle)?;
    let handle = u64::from_le_bytes(handle) as HANDLE;
    ensure!(!handle.is_null(), "Missing document handle");
    let file = unsafe { File::from_raw_handle(handle) };
    let stop = AtomicBool::new(false);
    let cancel = Cancellation::new(&stop, &stop);
    let mut output = BufWriter::new(io::stdout().lock());
    let mut remaining = OUTPUT_LIMIT;
    let mut failure = None;
    let visit = |text: &str| {
        if text.is_empty() {
            return false;
        }
        let write = (|| -> Result<()> {
            ensure!(
                text.len() <= FRAME_LIMIT,
                "Document text segment exceeds limit"
            );
            remaining = remaining
                .checked_sub(text.len() + 4)
                .context("Document text exceeds limit")?;
            output.write_all(&(text.len() as u32).to_le_bytes())?;
            output.write_all(text.as_bytes())?;
            output.flush()?;
            Ok(())
        })();
        failure = write.err();
        failure.is_some()
    };
    let parsed = if ext == "pdf" || pdf_lines {
        pdf::matches_mapped(&file, pdf_lines, &cancel, visit)
    } else {
        office::matches(&file, ext, &cancel, visit)
    };
    if let Some(error) = failure {
        return Err(error);
    }
    let status = match parsed {
        Ok(_) => DONE,
        // Preserve OS read failures. Parsers also use io::Error for invalid
        // container data and truncated records with no underlying OS error.
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.raw_os_error().is_some()) =>
        {
            return Err(error);
        }
        Err(_) => UNSUPPORTED,
    };
    output.write_all(&status.to_le_bytes())?;
    Ok(output.flush()?)
}

#[cfg(test)]
#[test]
fn timed_out_worker_is_reaped_even_when_the_pipe_is_silent() {
    let stop = AtomicBool::new(false);
    let cancel = Cancellation::new(&stop, &stop);
    let job = parser_job(false).unwrap();
    // A suspended child cannot write, exit or cooperate with cancellation.
    let child = Command::new(std::env::current_exe().unwrap())
        .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let worker = Worker { child, job };
    let process = unsafe { owned(OpenProcess(PROCESS_SYNCHRONIZE, 0, worker.child.id())).unwrap() };
    let result = read_output(
        worker,
        cancel.with_timeout(Duration::from_millis(40)),
        |_| false,
    );
    assert!(result.unwrap_err().is::<super::DocumentTimeout>());
    assert_eq!(
        unsafe { WaitForSingleObject(process.as_raw_handle(), 0) },
        WAIT_OBJECT_0
    );
    cancel.check().unwrap();
}

#[cfg(test)]
#[test]
fn completed_text_result_passes_a_waiting_pdf_and_cancels_promptly() {
    use crate::{content::Request, index, search};
    use rusqlite::Connection;
    use std::{
        ffi::OsStr,
        sync::{Arc, atomic::Ordering},
        time::Instant,
    };

    if thread::available_parallelism().map_or(1, usize::from) < 2 {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let db = Connection::open_in_memory().unwrap();
    index::schema(&db).unwrap();
    index::finish(&db, false).unwrap();
    let root = index::put(&db, 0, temp.path().as_os_str(), 16, None, None, None).unwrap();
    index::put(&db, root, OsStr::new("a.pdf"), 0, None, None, None).unwrap();
    let text = index::put(&db, root, OsStr::new("z.txt"), 0, None, None, None).unwrap();
    File::create(temp.path().join("a.pdf"))
        .unwrap()
        .set_len(ISOLATION_THRESHOLD)
        .unwrap();
    std::fs::write(temp.path().join("z.txt"), "needle").unwrap();

    let options = search::Options {
        content: Some(search::ContentSearch::Preset(Request {
            text: "needle".into(),
            types: "all".into(),
            ..Default::default()
        })),
        document_cache_mib: Some(0),
        ..Default::default()
    };
    let plan = search::plan(&db, "", &options, None).unwrap();
    let stopped = Arc::new(AtomicBool::new(false));
    let cancel = Cancellation::new(&stopped, &stopped);
    let _block_pdf = ParserSlot::acquire(&cancel).unwrap();
    let (completed, reply) = mpsc::sync_channel(1);
    let mut timeout = false;
    let (hit, elapsed) = thread::scope(|scope| {
        let flag = stopped.clone();
        scope.spawn(move || {
            let result = search::stream_until_ready(&db, &plan, flag.clone(), None, true, |id| {
                if let Some(id) = id {
                    let _ = completed.send((id, Instant::now()));
                    flag.store(true, Ordering::Relaxed);
                }
                Ok(())
            });
            assert!(result.is_err());
        });
        match reply.recv_timeout(Duration::from_secs(3)) {
            Ok(hit) => hit,
            Err(_) => {
                timeout = true;
                stopped.store(true, Ordering::Relaxed);
                (0, Instant::now())
            }
        }
    });
    assert!(!timeout, "A ready text match waited for the PDF");
    assert_eq!(hit, text);
    assert!(elapsed.elapsed() < Duration::from_secs(1));
}
