//! Local transport for MFT directory discovery and journal replay. No client-supplied
//! path is opened by SYSTEM. A connection can name only a drive letter and a USN.
use super::*;
use anyhow::Context;
use std::{
    ffi::OsStr,
    io::{BufReader, BufWriter, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows_service::{
    define_windows_service,
    service::*,
    service_control_handler::{self, ServiceControlHandlerResult as Reply},
    service_dispatcher,
    service_manager::*,
};
use windows_sys::Win32::{Security::Authorization::*, System::Pipes::*};
const NAME: &str = "RSeekLiteNTFS";
const PIPE: &str = r"\\.\pipe\RSeekLite.NTFS.v1";
fn manager(access: ServiceManagerAccess) -> Result<ServiceManager> {
    Ok(ServiceManager::local_computer(None::<&str>, access)?)
}
fn binary() -> Result<PathBuf> {
    unsafe {
        use windows::Win32::{
            System::Com::CoTaskMemFree,
            UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
        };
        let path = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)?;
        let dir = PathBuf::from(OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Ok(dir.join("RSeekLite Service").join("RSeekLite.exe"))
    }
}
pub fn elevated() -> Result<bool> {
    unsafe {
        let mut h = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let h = OwnedHandle::from_raw_handle(h);
        let mut value = TOKEN_ELEVATION::default();
        let mut n = 0;
        ensure!(
            GetTokenInformation(
                h.as_raw_handle(),
                TokenElevation,
                (&mut value as *mut TOKEN_ELEVATION).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut n
            ) != 0,
            "Cannot query process token"
        );
        Ok(value.TokenIsElevated != 0)
    }
}
fn stop(service: &Service) -> Result<()> {
    if service.query_status()?.current_state != ServiceState::Stopped {
        service.stop()?;
        let start = Instant::now();
        while service.query_status()?.current_state != ServiceState::Stopped {
            ensure!(
                start.elapsed() < Duration::from_secs(20),
                "Service stop timed out"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}
pub fn install(remove: bool) -> Result<()> {
    if !elevated()? {
        return crate::shell::elevate(if remove {
            "--uninstall-service"
        } else {
            "--install-service"
        });
    }
    let scm = manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let rights = ServiceAccess::QUERY_STATUS
        | ServiceAccess::START
        | ServiceAccess::STOP
        | ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::DELETE
        | ServiceAccess::QUERY_CONFIG;
    let dest = binary()?;
    let folder = dest.parent().unwrap();
    if folder.exists() {
        ensure!(
            fs::symlink_metadata(folder)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "Invalid service directory"
        );
    }
    let existing = match scm.open_service(NAME, rights) {
        Ok(s) => Some(s),
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => None,
        Err(e) => return Err(e.into()),
    };
    if let Some(svc) = &existing {
        stop(svc)?;
    }
    if remove {
        if existing.is_none() {
            return Ok(());
        }
        if let Some(svc) = existing {
            svc.delete()?;
            drop(svc);
        }
        if dest.exists() {
            fs::remove_file(&dest)?;
        }
        let _ = fs::remove_dir(folder);
        return Ok(());
    }
    fs::create_dir_all(folder)?;
    ensure!(
        fs::symlink_metadata(folder)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "Invalid service directory"
    );
    // Pin the opened source image while copying. The destination inherits Program Files ACLs.
    let source = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(std::env::current_exe()?)?;
    let mut temp = tempfile::NamedTempFile::new_in(folder)?;
    io::copy(&mut &source, &mut temp)?;
    temp.as_file().sync_all()?;
    temp.persist(&dest)?;
    let info = ServiceInfo {
        name: NAME.into(),
        display_name: "RSeekLite NTFS".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: dest,
        launch_arguments: vec!["--service".into()],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let svc = match existing {
        Some(s) => {
            s.change_config(&info)?;
            s
        }
        None => scm.create_service(&info, rights)?,
    };
    svc.set_description("Provides local, user-filtered NTFS change notifications for RSeekLite.")?;
    // Restrict the token of the next service process to traversal and client impersonation.
    use windows_sys::Win32::System::Services::{
        ChangeServiceConfig2W, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
        SERVICE_REQUIRED_PRIVILEGES_INFOW,
    };
    let mut names = crate::tray::wide("SeChangeNotifyPrivilege\0SeImpersonatePrivilege\0");
    let required = SERVICE_REQUIRED_PRIVILEGES_INFOW {
        pmszRequiredPrivileges: names.as_mut_ptr(),
    };
    ensure!(
        unsafe {
            ChangeServiceConfig2W(
                svc.raw_handle(),
                SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
                (&required as *const SERVICE_REQUIRED_PRIVILEGES_INFOW).cast(),
            )
        } != 0,
        "Cannot restrict service privileges"
    );
    svc.start::<&OsStr>(&[])?;
    let _ = crate::tray::signal("reload");
    Ok(())
}
define_windows_service!(entry, service_main);
pub fn run() -> Result<()> {
    Ok(service_dispatcher::start(NAME, entry)?)
}
fn service_main(_: Vec<OsString>) {
    let _ = dispatch();
}
fn dispatch() -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let handle = service_control_handler::register(NAME, move |cmd| match cmd {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = tx.send(());
            Reply::NoError
        }
        ServiceControl::Interrogate => Reply::NoError,
        _ => Reply::NotImplemented,
    })?;
    let status = |state| ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::ZERO,
        process_id: None,
    };
    let first = server_pipe(true)?;
    handle.set_service_status(status(ServiceState::Running))?;
    std::thread::spawn(move || {
        let _ = serve(first);
    });
    rx.recv()?;
    handle.set_service_status(status(ServiceState::Stopped))?;
    Ok(())
}
fn server_pipe(first: bool) -> Result<File> {
    unsafe {
        let mut sd = ptr::null_mut();
        let acl = crate::tray::wide("D:P(A;;GA;;;SY)(A;;0x12019b;;;AU)");
        ensure!(
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                acl.as_ptr(),
                1,
                &mut sd,
                ptr::null_mut()
            ) != 0,
            "Invalid pipe ACL"
        );
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let h = CreateNamedPipeW(
            crate::tray::wide(PIPE).as_ptr(),
            PIPE_ACCESS_DUPLEX
                | if first {
                    FILE_FLAG_FIRST_PIPE_INSTANCE
                } else {
                    0
                },
            PIPE_REJECT_REMOTE_CLIENTS,
            16,
            65536,
            4096,
            200,
            &sa,
        );
        let err = io::Error::last_os_error();
        LocalFree(sd);
        if h == INVALID_HANDLE_VALUE {
            return Err(err.into());
        }
        Ok(File::from_raw_handle(h))
    }
}
fn serve(mut pipe: File) -> Result<()> {
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        if unsafe { ConnectNamedPipe(pipe.as_raw_handle(), ptr::null_mut()) } == 0
            && io::Error::last_os_error().raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32)
        {
            pipe = server_pipe(false)?;
            continue;
        }
        let next = server_pipe(false)?;
        if active.load(Ordering::Acquire) < 12 {
            let count = active.clone();
            count.fetch_add(1, Ordering::AcqRel);
            std::thread::spawn(move || {
                let _ = reply(&mut pipe);
                unsafe {
                    FlushFileBuffers(pipe.as_raw_handle());
                    DisconnectNamedPipe(pipe.as_raw_handle());
                }
                count.fetch_sub(1, Ordering::AcqRel);
            });
        }
        pipe = next;
    }
}
struct AsClient;
impl AsClient {
    fn new(h: HANDLE) -> Result<Self> {
        if unsafe { ImpersonateNamedPipeClient(h) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self)
    }
}
impl Drop for AsClient {
    fn drop(&mut self) {
        if unsafe { RevertToSelf() } == 0 {
            std::process::abort();
        }
    }
}
fn readable_parent(vol: &File, frn: u64, pipe: HANDLE) -> Option<PathBuf> {
    let _client = AsClient::new(pipe).ok()?;
    let p = directory(vol, frn).ok()?;
    for parent in p.ancestors() {
        let m = fs::symlink_metadata(parent).ok()?;
        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
        fs::read_dir(parent).ok()?;
    }
    Some(p)
}
fn frame(w: &mut impl Write, kind: u8, frn: u64, reason: u32, p: &Path) -> Result<()> {
    let raw = index::raw(p.as_os_str());
    ensure!(raw.len() <= 65534, "Path too long");
    w.write_all(&[kind])?;
    w.write_all(&frn.to_le_bytes())?;
    w.write_all(&reason.to_le_bytes())?;
    w.write_all(&(raw.len() as u32).to_le_bytes())?;
    w.write_all(&raw)?;
    Ok(())
}
// Enumerate each authorized directory once to capture all hard-link names,
// 64-bit references, sizes and dates missing from USN_RECORD_V2.
fn entries(
    dir: &Path,
    mut visit: impl FnMut(&OsStr, u64, u32, [i64; 3]) -> Result<()>,
) -> Result<()> {
    use std::mem::offset_of;
    let f = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir)?;
    let mut aligned = vec![0u64; 8192];
    let mut class = FileIdBothDirectoryRestartInfo;
    loop {
        let ok = unsafe {
            GetFileInformationByHandleEx(
                f.as_raw_handle(),
                class,
                aligned.as_mut_ptr().cast(),
                (aligned.len() * 8) as u32,
            )
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            if matches!(e.raw_os_error(), Some(18 | 38)) {
                return Ok(());
            }
            return Err(e.into());
        }
        class = FileIdBothDirectoryInfo;
        // Windows fills a chain of variable-sized records in the aligned caller-owned buffer.
        let mut b =
            unsafe { std::slice::from_raw_parts(aligned.as_ptr().cast::<u8>(), aligned.len() * 8) };
        let start = offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
        loop {
            ensure!(b.len() >= start, "Short directory record");
            let next = u32at(b, 0) as usize;
            let n = u32at(b, offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength)) as usize;
            ensure!(
                n % 2 == 0
                    && start + n <= b.len()
                    && (next == 0 || (next >= start + n && next <= b.len())),
                "Invalid directory record"
            );
            let name = index::os(&b[start..start + n])?;
            if Path::new(&name).file_name() == Some(&name) {
                let stamp = |offset| u64at(b, offset) as i64 / 10_000_000 - 11_644_473_600;
                let data = [
                    u64at(b, offset_of!(FILE_ID_BOTH_DIR_INFO, EndOfFile)) as i64,
                    stamp(offset_of!(FILE_ID_BOTH_DIR_INFO, LastWriteTime)),
                    stamp(offset_of!(FILE_ID_BOTH_DIR_INFO, CreationTime)),
                ];
                visit(
                    &name,
                    u64at(b, offset_of!(FILE_ID_BOTH_DIR_INFO, FileId)),
                    u32at(b, offset_of!(FILE_ID_BOTH_DIR_INFO, FileAttributes)),
                    data,
                )?;
            }
            if next == 0 {
                break;
            }
            b = &b[next..];
        }
    }
}
fn reply(pipe: &mut File) -> Result<()> {
    let mut req = [0; 30];
    pipe.read_exact(&mut req)?;
    ensure!(
        &req[..4] == b"RSL1" && req[5].is_ascii_uppercase() && matches!(req[4], b'E' | b'J'),
        "Invalid request"
    );
    let op = req[4];
    let vol = volume(req[5])?;
    let j = journal(&vol)?;
    let mut cursor = u64at(&req, 6) as i64;
    if op == b'J' {
        ensure!(
            valid_cursor(u64at(&req, 22) as i64, u64at(&req, 14) as i64, cursor, &j),
            "Journal reset"
        );
    }
    let h = pipe.as_raw_handle();
    let mut w = BufWriter::new(pipe);
    for v in [j.serial, j.id, j.first, j.next] {
        w.write_all(&v.to_le_bytes())?;
    }
    let mut buf = vec![0; 262144];
    let mut seen = HashMap::<u64, Option<PathBuf>>::new();
    if op == b'E' {
        let mut pos = 0u64;
        loop {
            let mut args = [0; 24];
            args[..8].copy_from_slice(&pos.to_le_bytes());
            args[16..].copy_from_slice(&i64::MAX.to_le_bytes());
            let n = match ioctl(&vol, FSCTL_ENUM_USN_DATA, &args, &mut buf) {
                Ok(n) => n,
                Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) => break,
                Err(e) => return Err(e.into()),
            };
            ensure!(n >= 8 && u64at(&buf, 0) > pos, "MFT cursor stalled");
            pos = u64at(&buf, 0);
            records(&buf[8..n], |r| {
                if r.attr & 16 != 0
                    && r.attr & 1024 == 0
                    && let Some(p) = readable_parent(&vol, r.frn, h)
                {
                    let _client = AsClient::new(h)?;
                    frame(&mut w, 1, r.frn, 0, &p)?;
                    if let Err(e) = entries(&p, |name, id, attr, times| {
                        frame(&mut w, 3, id, attr, Path::new(name))?;
                        for v in times {
                            w.write_all(&v.to_le_bytes())?;
                        }
                        Ok(())
                    }) {
                        if !e.downcast_ref::<io::Error>().is_some_and(|e| {
                            matches!(
                                e.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                            )
                        }) {
                            return Err(e);
                        }
                    }
                }
                Ok(())
            })?;
        }
        cursor = j.next;
    } else {
        while cursor < j.next {
            let mut args = [0; 40];
            args[..8].copy_from_slice(&cursor.to_le_bytes());
            args[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
            args[32..].copy_from_slice(&j.id.to_le_bytes());
            let n = ioctl(&vol, FSCTL_READ_USN_JOURNAL, &args, &mut buf)?;
            ensure!(
                n >= 8 && u64at(&buf, 0) as i64 > cursor,
                "USN cursor stalled"
            );
            cursor = u64at(&buf, 0) as i64;
            records(&buf[8..n], |r| {
                if seen.len() >= 256 {
                    seen.clear();
                }
                let dir = seen
                    .entry(r.parent)
                    .or_insert_with(|| readable_parent(&vol, r.parent, h));
                if let Some(parent) = dir
                    && Path::new(&r.name).file_name() == Some(&r.name)
                {
                    frame(&mut w, 2, r.frn, r.reason, &parent.join(&r.name))?;
                }
                Ok(())
            })?;
        }
    }
    w.write_all(&[0])?;
    w.write_all(&cursor.to_le_bytes())?;
    w.flush()?;
    Ok(())
}
pub fn available() -> bool {
    server_pid().is_ok()
}
fn server_pid() -> Result<u32> {
    let scm = manager(ServiceManagerAccess::CONNECT)?;
    scm.open_service(NAME, ServiceAccess::QUERY_STATUS)?
        .query_status()?
        .process_id
        .context("NTFS service is stopped")
}
fn receive(
    root: &Path,
    state: Option<(i64, i64, i64)>,
    mut consume: impl FnMut(u8, u64, u32, &Path, Option<[i64; 3]>) -> Result<()>,
) -> Result<(i64, i64, i64)> {
    let pid = server_pid()?;
    let name = root.to_string_lossy();
    let letter = name
        .as_bytes()
        .first()
        .copied()
        .context("Invalid drive")?
        .to_ascii_uppercase();
    ensure!(
        name.len() == 3 && letter.is_ascii_uppercase(),
        "Expected drive root"
    );
    let mut pipe = OpenOptions::new()
        .access_mode(FILE_READ_DATA | FILE_WRITE_DATA | SYNCHRONIZE)
        .custom_flags(SECURITY_SQOS_PRESENT | SECURITY_IMPERSONATION)
        .open(PIPE)?;
    let mut server = 0;
    ensure!(
        unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut server) } != 0
            && pid == server,
        "Unverified NTFS service"
    );
    let mut req = [0; 30];
    req[..4].copy_from_slice(b"RSL1");
    req[4] = if state.is_some() { b'J' } else { b'E' };
    req[5] = letter;
    if let Some((serial, id, cursor)) = state {
        req[6..14].copy_from_slice(&cursor.to_le_bytes());
        req[14..22].copy_from_slice(&id.to_le_bytes());
        req[22..30].copy_from_slice(&serial.to_le_bytes());
    }
    pipe.write_all(&req)?;
    let mut reader = BufReader::new(pipe);
    let mut header = [0; 32];
    reader.read_exact(&mut header)?;
    let mut tag = [0];
    loop {
        reader.read_exact(&mut tag)?;
        if tag[0] == 0 {
            break;
        }
        ensure!(
            if state.is_some() {
                tag[0] == 2
            } else {
                matches!(tag[0], 1 | 3)
            },
            "Invalid service frame"
        );
        let mut head = [0; 16];
        reader.read_exact(&mut head)?;
        let len = u32at(&head, 12) as usize;
        ensure!(len <= 65534 && len % 2 == 0, "Invalid service path");
        let mut raw = vec![0; len];
        reader.read_exact(&mut raw)?;
        let path = PathBuf::from(index::os(&raw)?);
        let data = if tag[0] == 3 {
            ensure!(
                path.file_name() == Some(path.as_os_str()),
                "Invalid filename frame"
            );
            let mut metadata = [0; 24];
            reader.read_exact(&mut metadata)?;
            Some([
                u64at(&metadata, 0) as i64,
                u64at(&metadata, 8) as i64,
                u64at(&metadata, 16) as i64,
            ])
        } else {
            ensure!(
                index::within(&path, root)
                    && !path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir)),
                "Service volume mismatch"
            );
            None
        };
        crate::watcher::check_stop()?;
        consume(tag[0], u64at(&head, 0), u32at(&head, 8), &path, data)?;
    }
    let mut tail = [0; 8];
    reader.read_exact(&mut tail)?;
    Ok((
        u64at(&header, 0) as i64,
        u64at(&header, 8) as i64,
        i64::from_le_bytes(tail),
    ))
}
pub(super) fn initial(db: &Connection, c: &Config, p: &Path) -> Result<u64> {
    db.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS by_parent ON files(parent,raw)")?;
    let root = index::entry(db, c, p, 0, p.as_os_str(), &fs::metadata(p)?)?;
    let mut parent = None;
    let (serial, journal, next) = receive(p, None, |kind, frn, attr, part, data| {
        if kind == 1 {
            parent = None;
            if !index::excluded(c, part)
                && let Some(id) = ensure_dir(db, c, p, part)?
            {
                db.execute(
                    "INSERT OR IGNORE INTO refs VALUES(?,?,?)",
                    params![root, frn as i64, id],
                )?;
                parent = Some((id, part.to_owned()));
            }
        } else if let Some((id, dir)) = &parent
            && !index::excluded(c, &dir.join(part))
        {
            let [size, modified, created] = data.context("Missing entry metadata")?;
            let child = index::put(
                db,
                *id,
                part.as_os_str(),
                if c.attributes {
                    attr
                } else {
                    attr & (16 | 1024)
                },
                (c.sizes && attr & 16 == 0).then_some(size),
                c.modified.then_some(modified),
                Some(created),
            )?;
            db.execute(
                "INSERT OR IGNORE INTO refs VALUES(?,?,?)",
                params![root, frn as i64, child],
            )?;
        }
        Ok(())
    })?;
    db.execute(
        "INSERT INTO volume VALUES(?,?,?,?,?)",
        params![root, serial, journal, next, volume_guid(p)],
    )?;
    changes(db, c, p, root, (serial, journal, next))?;
    Ok(db.query_row("WITH RECURSIVE tree(id) AS (VALUES(?) UNION ALL SELECT f.id FROM files f JOIN tree t ON f.parent=t.id) SELECT count(*) FROM tree",[root],|r|r.get(0))?)
}
pub(super) fn changes(
    db: &Connection,
    c: &Config,
    p: &Path,
    root: i64,
    state: (i64, i64, i64),
) -> Result<()> {
    let (_, _, cursor) = receive(p, Some(state), |_, _, reason, path, _| {
        if !index::excluded(c, path) {
            crate::watcher::refresh(db, c, path)?;
            if reason & USN_REASON_HARD_LINK_CHANGE != 0 {
                refresh_links(db, c, p, path)?;
            }
        }
        Ok(())
    })?;
    db.execute(
        "UPDATE volume SET next=? WHERE root=?",
        params![cursor, root],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn directory_record_batches_include_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        fs::write(&first, b"size").unwrap();
        fs::hard_link(first, dir.path().join("alias")).unwrap();
        for n in 0..800 {
            File::create(dir.path().join(format!("item-{n}"))).unwrap();
        }
        let mut items = std::collections::HashMap::new();
        entries(dir.path(), |n, id, _, data| {
            items.insert(n.to_owned(), (id, data[0]));
            Ok(())
        })
        .unwrap();
        assert_eq!(items.len(), 802);
        assert_eq!(items[OsStr::new("alias")], items[OsStr::new("first")]);
        assert_eq!(items[OsStr::new("alias")].1, 4);
    }
}
