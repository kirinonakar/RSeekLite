//! Local transport for MFT directory discovery and journal replay. No client-supplied
//! path is opened by SYSTEM. A connection can name only a drive letter and a USN.
use super::*;
use anyhow::Context;
use std::{
    collections::HashSet,
    ffi::OsStr,
    io::{BufReader, BufWriter, Read, Write},
    os::windows::ffi::OsStrExt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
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
const IDLE_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
static SERVICE_USED: AtomicU32 = AtomicU32::new(0);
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
    match service.query_status()?.current_state {
        ServiceState::Stopped => return Ok(()),
        ServiceState::StopPending => {}
        _ => match service.stop() {
            Ok(_) => {}
            Err(windows_service::Error::Winapi(e))
                if e.raw_os_error() == Some(ERROR_SERVICE_NOT_ACTIVE as i32) =>
            {
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        },
    }
    let start = Instant::now();
    while service.query_status()?.current_state != ServiceState::Stopped {
        ensure!(
            start.elapsed() < Duration::from_secs(20),
            "Service stop timed out"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn grant_interactive_start(service: &Service) -> Result<()> {
    unsafe {
        let handle = service.raw_handle().cast();
        let mut old_acl = ptr::null_mut();
        let mut descriptor = ptr::null_mut();
        let result = GetSecurityInfo(
            handle,
            SE_SERVICE,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut old_acl,
            ptr::null_mut(),
            &mut descriptor,
        );
        if result != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(result as i32).into());
        }
        if old_acl.is_null() {
            LocalFree(descriptor);
            return Ok(());
        }
        let mut sid = [0u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(4)];
        let mut sid_size = size_of_val(&sid) as u32;
        if CreateWellKnownSid(
            WinInteractiveSid,
            ptr::null_mut(),
            sid.as_mut_ptr().cast(),
            &mut sid_size,
        ) == 0
        {
            let error = io::Error::last_os_error();
            LocalFree(descriptor);
            return Err(error.into());
        }
        let access = EXPLICIT_ACCESS_W {
            grfAccessPermissions: ServiceAccess::START.bits(),
            grfAccessMode: GRANT_ACCESS,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: sid.as_mut_ptr().cast(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut updated = ptr::null_mut();
        let mut result = SetEntriesInAclW(1, &access, old_acl, &mut updated);
        LocalFree(descriptor);
        if result == ERROR_SUCCESS {
            result = SetSecurityInfo(
                handle,
                SE_SERVICE,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                updated,
                ptr::null(),
            );
            LocalFree(updated.cast());
        }
        if result != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(result as i32).into());
        }
        Ok(())
    }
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
        | ServiceAccess::QUERY_CONFIG
        | ServiceAccess::READ_CONTROL
        | ServiceAccess::WRITE_DAC;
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
        // Clearing temp images lets the service directory be removed completely.
        crate::config::remove_stale_temps(folder);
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
    // A previous interrupted copy may still hold a temp image beside the target.
    crate::config::remove_stale_temps(folder);
    // Pin the opened source image while copying. The destination inherits Program Files ACLs.
    let source = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(std::env::current_exe()?)?;
    let mut temp = crate::config::temp_file(folder)?;
    io::copy(&mut &source, &mut temp)?;
    temp.as_file().sync_all()?;
    temp.persist(&dest)?;
    let info = ServiceInfo {
        name: NAME.into(),
        display_name: "RSeekLite NTFS".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::OnDemand,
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
    grant_interactive_start(&svc)?;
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
    let first = server_pipe_at(true, PIPE)?;
    handle.set_service_status(status(ServiceState::Running))?;
    let activity = Arc::new(Mutex::new(RequestActivity {
        running: 0,
        idle_since: Instant::now(),
        stopping: false,
    }));
    let requests = activity.clone();
    std::thread::spawn(move || {
        let _ = serve(first, &requests);
    });
    while matches!(
        rx.recv_timeout(Duration::from_millis(250)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ) {
        let mut activity = activity.lock().unwrap();
        if activity.stop_if_idle(Instant::now()) {
            break;
        }
    }
    handle.set_service_status(status(ServiceState::Stopped))?;
    Ok(())
}
fn server_pipe_at(first: bool, name: &str) -> Result<File> {
    unsafe {
        let mut sd = ptr::null_mut();
        let acl = crate::tray::wide("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12019b;;;AU)");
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
            crate::tray::wide(name).as_ptr(),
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
struct RequestActivity {
    running: usize,
    idle_since: Instant,
    stopping: bool,
}

impl RequestActivity {
    fn stop_if_idle(&mut self, now: Instant) -> bool {
        if self.running == 0 && now.duration_since(self.idle_since) >= IDLE_TIMEOUT {
            self.stopping = true;
        }
        self.stopping
    }
}

#[cfg(test)]
#[test]
fn service_waits_for_active_requests_before_exiting() {
    let now = Instant::now();
    let mut activity = RequestActivity {
        running: 1,
        idle_since: now,
        stopping: false,
    };
    assert!(!activity.stop_if_idle(now + IDLE_TIMEOUT));
    activity.running = 0;
    activity.idle_since = now + IDLE_TIMEOUT;
    assert!(!activity.stop_if_idle(now + IDLE_TIMEOUT));
    assert!(activity.stop_if_idle(now + IDLE_TIMEOUT * 2));
}

fn serve(mut pipe: File, activity: &Arc<Mutex<RequestActivity>>) -> Result<()> {
    loop {
        if unsafe { ConnectNamedPipe(pipe.as_raw_handle(), ptr::null_mut()) } == 0
            && io::Error::last_os_error().raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32)
        {
            pipe = server_pipe_at(false, PIPE)?;
            continue;
        }
        let next = server_pipe_at(false, PIPE)?;
        let accept = {
            let mut requests = activity.lock().unwrap();
            if requests.stopping {
                return Ok(());
            }
            let accept = requests.running < 12;
            if accept {
                requests.running += 1;
            }
            accept
        };
        if accept {
            let activity = activity.clone();
            std::thread::spawn(move || {
                if let Ok(req) = read_request(&mut pipe) {
                    let _ = reply_to(&mut pipe, req, false);
                    unsafe { FlushFileBuffers(pipe.as_raw_handle()) };
                }
                unsafe { DisconnectNamedPipe(pipe.as_raw_handle()) };
                let mut requests = activity.lock().unwrap();
                requests.running -= 1;
                requests.idle_since = Instant::now();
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
fn readable_parent(
    vol: &File,
    frn: u64,
    pipe: HANDLE,
    verified: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    let _client = AsClient::new(pipe).ok()?;
    let p = directory(vol, frn).ok()?;
    verify_directory_path(&p, verified)?;
    Some(p)
}
fn verify_directory_path(p: &Path, verified: &mut HashSet<PathBuf>) -> Option<()> {
    for parent in p.ancestors() {
        if verified.contains(parent) {
            break;
        }
        let m = fs::symlink_metadata(parent).ok()?;
        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
        fs::read_dir(parent).ok()?;
    }
    verified.extend(p.ancestors().map(Path::to_owned));
    Some(())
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

fn entry_frame(
    w: &mut impl Write,
    bytes: &mut Vec<u8>,
    name: &OsStr,
    id: u64,
    attr: u32,
    metadata: [i64; 3],
) -> Result<()> {
    bytes.clear();
    bytes.push(3);
    bytes.extend_from_slice(&id.to_le_bytes());
    bytes.extend_from_slice(&attr.to_le_bytes());
    bytes.extend_from_slice(&[0; 4]);
    for unit in name.encode_wide() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let len = bytes.len() - 17;
    ensure!(len <= 65534, "Entry name too long");
    bytes[13..17].copy_from_slice(&(len as u32).to_le_bytes());
    for value in metadata {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    w.write_all(bytes)?;
    Ok(())
}
// Enumerate each authorized directory once to capture all hard-link names,
// 64-bit references, sizes and dates missing from USN_RECORD_V2.
fn entries(
    dir: &File,
    aligned: &mut [u64],
    mut visit: impl FnMut(&OsStr, u64, u32, [i64; 3]) -> Result<()>,
) -> Result<()> {
    use std::mem::offset_of;
    let mut class = FileIdBothDirectoryRestartInfo;
    loop {
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir.as_raw_handle(),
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

fn mft_directories(vol: &File) -> Result<HashSet<u64>> {
    let mut ids = HashSet::new();
    let mut cursor = 0u64;
    let mut buffer = vec![0; 1024 * 1024];
    let mut args = [0; 24];
    args[16..].copy_from_slice(&i64::MAX.to_le_bytes());
    loop {
        args[..8].copy_from_slice(&cursor.to_le_bytes());
        let size = match ioctl(vol, FSCTL_ENUM_USN_DATA, &args, &mut buffer) {
            Ok(size) => size,
            Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) => return Ok(ids),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            size >= 8 && u64at(&buffer, 0) > cursor,
            "MFT cursor stalled"
        );
        cursor = u64at(&buffer, 0);
        record_bytes(&buffer[8..size], |record| {
            let attr = u32at(record, 52);
            if attr & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
                == FILE_ATTRIBUTE_DIRECTORY
            {
                ids.insert(u64at(record, 8));
            }
            Ok(())
        })?;
    }
}

fn stream_mft_entries(
    root: &Path,
    volume: u32,
    directories: &HashSet<u64>,
    w: &mut impl Write,
) -> Result<()> {
    let mut pending = vec![(root.to_owned(), None)];
    let mut buffer = vec![0u64; 8192];
    let mut message = Vec::with_capacity(512);
    while let Some((path, expected_id)) = pending.pop() {
        let opened = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path);
        let dir = match opened {
            Ok(dir) => dir,
            Err(e)
                if expected_id.is_some()
                    && matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // The caller already opened the directory. Verify that the path still names
        // the file enumerated by its parent and that it belongs to the chosen volume.
        if unsafe { GetFileInformationByHandle(dir.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        if info.dwVolumeSerialNumber != volume
            || info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
                != FILE_ATTRIBUTE_DIRECTORY
            || expected_id.is_some_and(|value| value != id)
        {
            ensure!(expected_id.is_some(), "MFT root changed");
            continue;
        }
        frame(w, 1, id, 0, &path)?;
        let result = entries(&dir, &mut buffer, |name, id, attr, metadata| {
            entry_frame(w, &mut message, name, id, attr, metadata)?;
            if attr & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
                == FILE_ATTRIBUTE_DIRECTORY
                && directories.contains(&id)
            {
                pending.push((path.join(name), Some(id)));
            }
            Ok(())
        });
        if let Err(e) = result
            && !(expected_id.is_some()
                && e.downcast_ref::<io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    )
                }))
        {
            return Err(e);
        }
    }
    Ok(())
}

fn initial_error(pipe: &mut File, message: &str) -> Result<()> {
    let msg = message.as_bytes();
    let len = msg.len().min(4096);
    pipe.write_all(b"ERR!")?;
    pipe.write_all(&(len as u32).to_le_bytes())?;
    pipe.write_all(&msg[..len])?;
    Ok(())
}
fn read_request(pipe: &mut File) -> io::Result<[u8; 30]> {
    let mut req = [0; 30];
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    // This byte-mode pipe has one reader. Read only once the entire header
    // is buffered, so a partial request cannot block a synchronous read.
    loop {
        let mut available = 0;
        if unsafe {
            PeekNamedPipe(
                pipe.as_raw_handle(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut available,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if available as usize >= req.len() {
            pipe.read_exact(&mut req)?;
            return Ok(req);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(20)));
    }
}
fn reply_to(pipe: &mut File, req: [u8; 30], create_missing: bool) -> Result<()> {
    ensure!(
        &req[..4] == b"RSL1" && req[5].is_ascii_uppercase() && matches!(req[4], b'E' | b'J' | b'H'),
        "Invalid request"
    );
    let op = req[4];
    let vol = match volume(req[5]) {
        Ok(f) => f,
        Err(e) => {
            initial_error(pipe, &e.to_string())?;
            return Err(e.into());
        }
    };
    let j = match journal(&vol) {
        Ok(j) => j,
        Err(e)
            if create_missing
                && e.downcast_ref::<io::Error>()
                    .is_some_and(|v| v.raw_os_error() == Some(ERROR_JOURNAL_NOT_ACTIVE as i32)) =>
        {
            let write = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(7)
                .open(format!(r"\\.\{}:", req[5] as char))?;
            ioctl(&write, FSCTL_CREATE_USN_JOURNAL, &[0; 16], &mut [])?;
            journal(&vol)?
        }
        Err(e) => {
            initial_error(pipe, &format!("{e:#}"))?;
            return Err(e);
        }
    };
    let mut cursor = u64at(&req, 6) as i64;
    if op == b'J' {
        ensure!(
            valid_cursor(u64at(&req, 22) as i64, u64at(&req, 14) as i64, cursor, &j),
            "Journal reset"
        );
    }
    let h = pipe.as_raw_handle();
    let mut w = BufWriter::with_capacity(64 * 1024, pipe);
    for v in [j.serial, j.id, j.first, j.next] {
        w.write_all(&v.to_le_bytes())?;
    }
    if op == b'E' {
        let ids = mft_directories(&vol)?;
        let _client = AsClient::new(h)?;
        let root = PathBuf::from(format!("{}:\\", req[5] as char));
        stream_mft_entries(&root, j.serial as u32, &ids, &mut w)?;
        cursor = j.next;
    } else if op == b'J' {
        let mut buf = vec![0; 262144];
        let mut seen = HashMap::<u64, Option<PathBuf>>::new();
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
            let mut verified = HashSet::new();
            records(&buf[8..n], |r| {
                if seen.len() >= 256 {
                    seen.clear();
                }
                let dir = seen
                    .entry(r.parent)
                    .or_insert_with(|| readable_parent(&vol, r.parent, h, &mut verified));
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
    w.write_all(&if op == b'H' { j.next } else { cursor }.to_le_bytes())?;
    w.flush()?;
    Ok(())
}
pub fn available() -> bool {
    LOCAL.with(|v| v.borrow().is_some()) || installed_available()
}
pub(super) fn installed_available() -> bool {
    manager(ServiceManagerAccess::CONNECT)
        .is_ok_and(|scm| scm.open_service(NAME, ServiceAccess::START).is_ok())
        || running_service_pid().is_ok()
}
fn running_service_pid() -> Result<u32> {
    let scm = manager(ServiceManagerAccess::CONNECT)?;
    scm.open_service(NAME, ServiceAccess::QUERY_STATUS)?
        .query_status()?
        .process_id
        .context("NTFS service is stopped")
}

fn start_service() -> Result<u32> {
    let scm = manager(ServiceManagerAccess::CONNECT)?;
    let status = scm.open_service(NAME, ServiceAccess::QUERY_STATUS)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        crate::watcher::check_stop()?;
        let state = status.query_status()?;
        match state.current_state {
            ServiceState::Running => return state.process_id.context("Missing NTFS service PID"),
            ServiceState::Stopped => {
                let service = scm.open_service(NAME, ServiceAccess::START)?;
                match service.start::<&OsStr>(&[]) {
                    Ok(()) => {}
                    Err(windows_service::Error::Winapi(e))
                        if e.raw_os_error() == Some(ERROR_SERVICE_ALREADY_RUNNING as i32) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            _ => {}
        }
        ensure!(Instant::now() < deadline, "Timed out starting NTFS service");
        std::thread::sleep(Duration::from_millis(40));
    }
}
pub fn wait_for_idle_service() {
    let pid = SERVICE_USED.load(Ordering::Relaxed);
    let deadline = Instant::now() + IDLE_TIMEOUT + Duration::from_millis(500);
    if pid != 0
        && let Ok(scm) = manager(ServiceManagerAccess::CONNECT)
        && let Ok(service) = scm.open_service(NAME, ServiceAccess::QUERY_STATUS)
    {
        while Instant::now() < deadline
            && service
                .query_status()
                .is_ok_and(|status| status.process_id == Some(pid))
        {
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

fn connect(address: &str, pid: u32) -> Result<File> {
    let pipe = OpenOptions::new()
        .access_mode(FILE_READ_DATA | FILE_WRITE_DATA | SYNCHRONIZE)
        .custom_flags(SECURITY_SQOS_PRESENT | SECURITY_IMPERSONATION)
        .open(address)
        .with_context(|| format!("Cannot connect to NTFS broker {pid}"))?;
    let mut server = 0;
    ensure!(
        unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut server) } != 0
            && pid == server,
        "Unverified NTFS service"
    );
    Ok(pipe)
}

fn connect_service() -> Result<File> {
    let deadline = Instant::now() + Duration::from_millis(200);
    loop {
        let pid = start_service()?;
        match connect(PIPE, pid) {
            Ok(pipe) => {
                SERVICE_USED.store(pid, Ordering::Relaxed);
                return Ok(pipe);
            }
            Err(e)
                if Instant::now() < deadline
                    && e.downcast_ref::<io::Error>()
                        .and_then(io::Error::raw_os_error)
                        .is_some_and(|code| {
                            [ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_NO_DATA]
                                .contains(&(code as u32))
                        }) =>
            {
                // The service may become idle between reading its status and opening the pipe.
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => return Err(e),
        }
    }
}

#[derive(Clone, Copy)]
enum Request {
    Enumerate,
    Checkpoint,
    Changes((i64, i64, i64)),
}

fn receive(
    root: &Path,
    request: Request,
    mut consume: impl FnMut(u8, u64, u32, &Path, Option<[i64; 3]>) -> Result<()>,
) -> Result<(i64, i64, i64)> {
    let letter = drive_letter(root).context("Expected drive root")?;
    let mut pipe = if matches!(request, Request::Enumerate) {
        connect_service()?
    } else {
        LOCAL.with(|local| match local.borrow().as_ref() {
            Some((address, pid)) => connect(address, *pid),
            None => connect_service(),
        })?
    };
    let mut req = [0; 30];
    req[..4].copy_from_slice(b"RSL1");
    req[4] = match request {
        Request::Enumerate => b'E',
        Request::Checkpoint => b'H',
        Request::Changes(_) => b'J',
    };
    req[5] = letter;
    if let Request::Changes((serial, id, cursor)) = request {
        req[6..14].copy_from_slice(&cursor.to_le_bytes());
        req[14..22].copy_from_slice(&id.to_le_bytes());
        req[22..30].copy_from_slice(&serial.to_le_bytes());
    }
    pipe.write_all(&req)?;
    let mut reader = BufReader::with_capacity(64 * 1024, pipe);
    let mut header = [0; 32];
    reader.read_exact(&mut header[..4])?;
    if &header[..4] == b"ERR!" {
        let mut n = [0; 4];
        reader.read_exact(&mut n)?;
        let len = u32::from_le_bytes(n) as usize;
        ensure!(len <= 4096, "Invalid broker message");
        let mut msg = vec![0; len];
        reader.read_exact(&mut msg)?;
        bail!("NTFS broker: {}", String::from_utf8_lossy(&msg));
    }
    reader.read_exact(&mut header[4..])?;
    let mut tag = [0];
    let mut raw = Vec::new();
    loop {
        reader.read_exact(&mut tag)?;
        if tag[0] == 0 {
            break;
        }
        ensure!(
            match request {
                Request::Enumerate => matches!(tag[0], 1 | 3),
                Request::Checkpoint => false,
                Request::Changes(_) => tag[0] == 2,
            },
            "Invalid service frame"
        );
        let mut head = [0; 16];
        reader.read_exact(&mut head)?;
        let len = u32at(&head, 12) as usize;
        ensure!(len <= 65534 && len % 2 == 0, "Invalid service path");
        raw.resize(len, 0);
        reader.read_exact(&mut raw)?;
        let path = PathBuf::from(index::os(&raw)?);
        let data = if tag[0] == 3 {
            index::validate_component(path.as_os_str())?;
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

struct MftIndex<'a> {
    db: &'a Connection,
    c: &'a Config,
    directories: HashMap<PathBuf, i64>,
    listed: HashSet<i64>,
    parent: Option<(PathBuf, i64)>,
    count: u64,
}

impl MftIndex<'_> {
    fn select_directory(&mut self, path: PathBuf) -> Result<()> {
        self.parent = None;
        if index::excluded(self.c, &path) {
            return Ok(());
        }

        // MFT records arrive in file-reference order. Insert any missing ancestors
        // now so each streamed file can be written directly under its parent.
        let mut missing = Vec::new();
        let mut parent = path
            .ancestors()
            .find_map(|dir| {
                let id = self.directories.get(dir).copied();
                if id.is_none() {
                    missing.push(dir);
                }
                id
            })
            .context("MFT directory has no indexed root")?;
        for dir in missing.into_iter().rev() {
            let meta = match fs::symlink_metadata(dir) {
                Ok(meta) => meta,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            };
            let attr = meta.file_attributes();
            if !meta.is_dir()
                || attr & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || index::excluded_entry(self.c, dir, attr)
            {
                return Ok(());
            }
            let name = dir.file_name().context("Invalid MFT directory name")?;
            parent = index::metadata_entry(self.db, self.c, parent, name, &meta)?;
            self.directories.insert(dir.to_owned(), parent);
            self.count += 1;
        }
        if self.listed.insert(parent) {
            self.parent = Some((path, parent));
        }
        Ok(())
    }

    fn add_entry(
        &mut self,
        name: &OsStr,
        attr: u32,
        [size, modified, created]: [i64; 3],
    ) -> Result<()> {
        let Some((dir, parent)) = &self.parent else {
            return Ok(());
        };
        let path = dir.join(name);
        if index::excluded_by_path(self.c, &path) || index::excluded_entry(self.c, &path, attr) {
            return Ok(());
        }
        let directory = attr & FILE_ATTRIBUTE_DIRECTORY != 0;
        if directory && self.directories.contains_key(&path) {
            return Ok(());
        }
        let item = index::Entry {
            name: name.to_owned(),
            attr,
            size,
            modified,
            created,
        };
        let id = index::put_scanned_entry(self.db, self.c, *parent, &item)?;
        if directory && attr & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            self.directories.insert(path, id);
        }
        self.count += 1;
        Ok(())
    }
}

pub(super) fn initial(
    db: &Connection,
    c: &Config,
    p: &Path,
    mut progress: impl FnMut(u64),
) -> Result<u64> {
    let metadata = fs::symlink_metadata(p)?;
    ensure!(
        metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "Expected an NTFS volume root"
    );
    let guid = volume_guid(p);
    let root = index::metadata_entry(db, c, 0, p.as_os_str(), &metadata)?;
    let mut scan = MftIndex {
        db,
        c,
        directories: HashMap::from([(p.to_owned(), root)]),
        listed: HashSet::new(),
        parent: None,
        count: 1,
    };
    let mut reported = 0;
    let (serial, journal_id, next) = receive(p, Request::Enumerate, |tag, _, attr, path, data| {
        if tag == 1 {
            // Keep the configured drive spelling when the service reports its canonical name.
            let mut components = path.components();
            components.next();
            components.next();
            scan.select_directory(p.join(components.as_path()))?;
        } else {
            scan.add_entry(
                path.as_os_str(),
                attr,
                data.context("Missing entry metadata")?,
            )?;
        }
        if scan.count - reported >= 8192 {
            progress(scan.count);
            reported = scan.count;
        }
        Ok(())
    })?;
    // The MFT enumeration may omit the volume's own directory record. Read that
    // one directory after the enumeration so the saved journal cursor covers it.
    if !scan.listed.contains(&root) {
        scan.select_directory(p.to_owned())?;
        let mut entries = index::Directory::open(p)?;
        while let Some(entry) = entries.next_entry()? {
            crate::watcher::check_stop()?;
            scan.add_entry(
                &entry.name,
                entry.attr,
                [entry.size, entry.modified, entry.created],
            )?;
        }
    }
    ensure!(
        volume_guid(p) == guid,
        "Volume changed during MFT enumeration"
    );
    Checkpoint {
        serial,
        journal_id,
        next,
        guid,
    }
    .save(db, root)?;
    Ok(scan.count)
}

pub(super) fn checkpoint(p: &Path) -> Result<(i64, i64, i64)> {
    receive(p, Request::Checkpoint, |_, _, _, _, _| {
        bail!("Unexpected checkpoint payload")
    })
}
pub(super) fn changes(
    db: &Connection,
    c: &Config,
    p: &Path,
    root: i64,
    state: (i64, i64, i64),
) -> Result<()> {
    let (_, _, cursor) = receive(p, Request::Changes(state), |_, _, reason, path, _| {
        if !index::excluded(c, path) {
            crate::watcher::refresh(db, c, path)?;
            if reason & USN_REASON_HARD_LINK_CHANGE != 0 {
                refresh_links(db, c, p, path)?;
            }
        }
        Ok(())
    })?;
    db.execute(
        "UPDATE volume SET next=?1 WHERE root=?2 AND next!=?1",
        params![cursor, root],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mft_listing_batches_follow_selected_directory_ids() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (folder, file) in [("present", "listed.txt"), ("new", "not-yet-listed.txt")] {
            let folder = root.join(folder);
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join(file), b"payload").unwrap();
        }
        let handle = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(root)
            .unwrap();
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        assert_ne!(
            unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) },
            0
        );
        let mut ids = HashSet::new();
        entries(&handle, &mut [0; 8192], |name, id, _, _| {
            if name == "present" {
                ids.insert(id);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(ids.len(), 1);
        let mut frames = Vec::new();
        stream_mft_entries(root, info.dwVolumeSerialNumber, &ids, &mut frames).unwrap();
        let includes = |name: &str| {
            let name = index::raw(OsStr::new(name));
            memchr::memmem::find(&frames, &name).is_some()
        };
        assert!(includes("listed.txt"));
        assert!(!includes("not-yet-listed.txt"));
    }

    #[test]
    fn initial_mft_stream_links_out_of_order_directories_and_keeps_file_metadata() {
        let fixture = tempfile::tempdir().unwrap();
        let p = fixture.path();
        let child = p.join("parent").join("child");
        let ignored = p.join("ignored");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir(&ignored).unwrap();
        let c = Config {
            targets: vec![p.to_owned()],
            exclude: vec![ignored.clone()],
            sizes: true,
            modified: true,
            attributes: true,
            ..Config::default()
        };
        let db = Connection::open_in_memory().unwrap();
        index::schema(&db).unwrap();
        let root =
            index::metadata_entry(&db, &c, 0, p.as_os_str(), &fs::metadata(p).unwrap()).unwrap();
        let mut scan = MftIndex {
            db: &db,
            c: &c,
            directories: HashMap::from([(p.to_owned(), root)]),
            listed: HashSet::new(),
            parent: None,
            count: 1,
        };

        scan.select_directory(child.clone()).unwrap();
        for name in ["file", "alias"] {
            scan.add_entry(OsStr::new(name), FILE_ATTRIBUTE_HIDDEN, [25, 40, 30])
                .unwrap();
        }
        scan.select_directory(ignored).unwrap();
        scan.add_entry(OsStr::new("ignored-file"), 0, [0; 3])
            .unwrap();
        scan.select_directory(p.to_owned()).unwrap();
        scan.add_entry(OsStr::new("parent"), FILE_ATTRIBUTE_DIRECTORY, [0; 3])
            .unwrap();
        scan.select_directory(child.clone()).unwrap();
        scan.add_entry(OsStr::new("file"), 0, [0; 3]).unwrap();

        assert_eq!(scan.count, 5);
        let file = index::find(&db, &c, &child.join("file")).unwrap().unwrap();
        let row: (u32, i64, i64, i64) = db
            .query_row(
                "SELECT attr,size,mtime,ctime FROM files WHERE id=?",
                [file],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(row, (FILE_ATTRIBUTE_HIDDEN, 25, 40, 30));
        assert!(
            index::find(&db, &c, &child.join("alias"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn invalid_initial_mft_checkpoint_rebuilds_the_drive_rows_from_disk() {
        let fixture = tempfile::tempdir().unwrap();
        let p = fixture.path();
        let actual = p.join("actual.txt");
        fs::write(&actual, b"data").unwrap();
        let c = Config {
            targets: vec![p.to_owned()],
            ..Config::default()
        };
        let db = Connection::open_in_memory().unwrap();
        index::schema(&db).unwrap();
        let root =
            index::metadata_entry(&db, &c, 0, p.as_os_str(), &fs::metadata(p).unwrap()).unwrap();
        let stale = p.join("stale.txt");
        index::put(&db, root, stale.file_name().unwrap(), 0, None, None, None).unwrap();
        db.execute("INSERT INTO volume VALUES(?,0,0,0,'old volume')", [root])
            .unwrap();
        index::finish(&db, false).unwrap();

        assert_eq!(finish_initial(&db, &c, p, true).unwrap(), Some(2));
        assert!(index::find(&db, &c, &actual).unwrap().is_some());
        assert!(index::find(&db, &c, &stale).unwrap().is_none());
        assert!(
            index::sources(&db).unwrap()[&p.display().to_string()]
                .starts_with("Directory fallback")
        );
    }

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
        let handle = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dir.path())
            .unwrap();
        entries(&handle, &mut [0; 8192], |n, id, _, data| {
            items.insert(n.to_owned(), (id, data[0]));
            Ok(())
        })
        .unwrap();
        assert_eq!(items.len(), 802);
        assert_eq!(items[OsStr::new("alias")], items[OsStr::new("first")]);
        assert_eq!(items[OsStr::new("alias")].1, 4);
    }
}

thread_local! {static LOCAL:RefCell<Option<(String,u32)>>=const{RefCell::new(None)};}
fn broker_address(parent: u32) -> String {
    format!(r"\\.\pipe\RSeekLite.NTFS.temporary.{parent}")
}
fn broker_event(parent: u32) -> Vec<u16> {
    crate::tray::wide(format!(r"Local\RSeekLite.broker.stop.{parent}"))
}
pub struct TemporaryBroker {
    stop: OwnedHandle,
    process: OwnedHandle,
}
impl TemporaryBroker {
    pub fn start() -> Result<Self> {
        let parent = std::process::id();
        let address = broker_address(parent);
        let stop = unsafe { CreateEventW(ptr::null(), 1, 0, broker_event(parent).as_ptr()) };
        ensure!(!stop.is_null(), "Cannot create NTFS broker lifetime event");
        let stop = unsafe { OwnedHandle::from_raw_handle(stop) };
        let process =
            crate::shell::elevated_process(OsStr::new(&format!("--volume-broker {parent}")))?;
        let broker = Self { stop, process };
        let pid = unsafe { GetProcessId(broker.process.as_raw_handle()) };
        ensure!(pid != 0, "Cannot identify elevated NTFS broker");
        let start = Instant::now();
        loop {
            crate::watcher::check_stop()?;
            if unsafe { WaitNamedPipeW(crate::tray::wide(&address).as_ptr(), 100) } != 0 {
                break;
            }
            ensure!(
                unsafe { WaitForSingleObject(broker.process.as_raw_handle(), 0) } == WAIT_TIMEOUT,
                "Elevated NTFS broker exited during startup"
            );
            ensure!(
                start.elapsed() < Duration::from_secs(12),
                "Timed out starting NTFS broker"
            );
            std::thread::sleep(Duration::from_millis(35));
        }
        LOCAL.with(|v| *v.borrow_mut() = Some((address, pid)));
        Ok(broker)
    }
}
impl Drop for TemporaryBroker {
    fn drop(&mut self) {
        LOCAL.with(|v| v.borrow_mut().take());
        unsafe {
            SetEvent(self.stop.as_raw_handle());
            WaitForSingleObject(self.process.as_raw_handle(), 1500);
        }
    }
}
pub fn temporary_server(parent: u32) -> Result<()> {
    ensure!(elevated()?, "NTFS broker requires elevation");
    let h = unsafe { OpenProcess(SYNCHRONIZE, 0, parent) };
    if h.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let owner = unsafe { OwnedHandle::from_raw_handle(h) };
    let address = broker_address(parent);
    let first = server_pipe_at(true, &address)?;
    let done = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    ensure!(!done.is_null(), "Cannot create broker stop event");
    let done = Arc::new(unsafe { OwnedHandle::from_raw_handle(done) });
    let signal = done.clone();
    std::thread::spawn(move || {
        let mut pipe = first;
        loop {
            let ok = unsafe { ConnectNamedPipe(pipe.as_raw_handle(), ptr::null_mut()) } != 0
                || io::Error::last_os_error().raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32);
            if !ok {
                break;
            }
            let mut client = 0;
            if unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut client) } != 0
                && client == parent
            {
                if let Ok(req) = read_request(&mut pipe) {
                    if &req[..5] == b"RSL1Q" {
                        break;
                    }
                    let _ = reply_to(&mut pipe, req, true);
                    unsafe { FlushFileBuffers(pipe.as_raw_handle()) };
                }
            }
            unsafe { DisconnectNamedPipe(pipe.as_raw_handle()) };
        }
        unsafe {
            SetEvent(signal.as_raw_handle());
        }
    });
    // An abandoned client cannot leave an elevated helper running.
    let stop = unsafe { OpenEventW(SYNCHRONIZE, 0, broker_event(parent).as_ptr()) };
    if stop.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let stop = unsafe { OwnedHandle::from_raw_handle(stop) };
    let handles = [
        owner.as_raw_handle(),
        done.as_raw_handle(),
        stop.as_raw_handle(),
    ];
    unsafe {
        WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE);
    }
    Ok(())
}
