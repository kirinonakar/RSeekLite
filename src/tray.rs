use crate::{
    config::{self, Config},
    watcher::{self, Command as EngineCommand},
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{OsStr, OsString},
    fs,
    hash::{Hash, Hasher},
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::{Child, Command},
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::GetLogicalDrives,
    System::{JobObjects::*, LibraryLoader::GetModuleHandleW, Registry::*, Threading::*},
    UI::{Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
};
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}
const COMMANDS: [&str; 8] = [
    "open",
    "quit",
    "rebuild",
    "reload",
    "rescan",
    "hide",
    "preferences",
    "fast",
];
fn event_name(cmd: &str) -> Result<Vec<u16>> {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    config::home()?.hash(&mut h);
    Ok(wide(format!(r"Local\RSeekLite-{:x}-{cmd}", h.finish())))
}
fn owned(h: HANDLE) -> Result<OwnedHandle> {
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(h) })
}
pub fn signal(cmd: &str) -> Result<bool> {
    let n = event_name(cmd)?;
    // The named event grants only its owner and SYSTEM access.
    unsafe {
        let h = OpenEventW(EVENT_MODIFY_STATE, 0, n.as_ptr());
        if h.is_null() {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(2) {
                Ok(false)
            } else {
                Err(e.into())
            };
        }
        let h = owned(h)?;
        ensure!(SetEvent(h.as_raw_handle()) != 0, "SetEvent failed");
    }
    Ok(true)
}

const FOLDER_REQUEST: &str = "search-folder.json";

pub fn queue_folder(scratch: &Path, folder: &Path) -> Result<()> {
    config::atomic_write(
        &scratch.join(FOLDER_REQUEST),
        &serde_json::to_vec(&config::SavedFolder::from(folder))?,
    )
}

pub fn take_folder(scratch: &Path) -> Result<Option<PathBuf>> {
    let pending = scratch.join(FOLDER_REQUEST);
    if !pending.try_exists()? {
        return Ok(None);
    }
    // Claim the request before reading it so a newer request remains available.
    let claim = tempfile::tempdir_in(scratch)?;
    let path = claim.path().join(FOLDER_REQUEST);
    match fs::rename(pending, &path) {
        Ok(()) => {
            let folder: config::SavedFolder = serde_json::from_slice(&fs::read(path)?)?;
            let folder = PathBuf::from(&folder);
            ensure!(folder.is_absolute(), "Search folder must be absolute");
            Ok(Some(folder))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[test]
fn folder_request_keeps_the_latest_path_and_is_consumed_once() {
    let scratch = tempfile::tempdir().unwrap();
    let scratch = scratch.path();
    let folder = scratch.join("한글 검색 % 폴더");
    assert_eq!(take_folder(scratch).unwrap(), None);
    queue_folder(scratch, &scratch.join("Previous folder")).unwrap();
    queue_folder(scratch, &folder).unwrap();
    assert_eq!(take_folder(scratch).unwrap(), Some(folder));
    assert_eq!(take_folder(scratch).unwrap(), None);
}

pub fn quit() -> Result<()> {
    let lock = match fs::OpenOptions::new()
        .write(true)
        .open(config::home()?.join("tray.lock"))
    {
        Ok(lock) => lock,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let _ = signal("ui-quit");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut requested = false;
    loop {
        match lock.try_lock() {
            Ok(()) => {
                if !requested {
                    let _ = signal("ui-quit");
                }
                return Ok(());
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if !requested {
                    requested = signal("quit")?;
                }
                ensure!(Instant::now() < deadline, "RSeekLite shutdown timed out");
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

pub(crate) fn host_running(home: &Path) -> Result<bool> {
    let lock = match fs::File::open(home.join("tray.lock")) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    match lock.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(error) => Err(error.into()),
    }
}
pub fn create_event(cmd: &str) -> Result<OwnedHandle> {
    let name = event_name(cmd)?;
    let mut desc = ptr::null_mut();
    unsafe {
        ensure!(
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide("D:P(A;;GA;;;OW)(A;;GA;;;SY)").as_ptr(),
                1,
                &mut desc,
                ptr::null_mut()
            ) != 0,
            "Invalid event security descriptor"
        );
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: desc,
            bInheritHandle: 0,
        };
        let h = CreateEventW(&sa, 0, 0, name.as_ptr());
        let already = GetLastError() == ERROR_ALREADY_EXISTS;
        LocalFree(desc);
        let h = owned(h)?;
        ensure!(!already, "Tray already active");
        Ok(h)
    }
}
pub fn hotkey(s: &str) -> Result<(u32, u32)> {
    let (mut mods, mut key) = (MOD_NOREPEAT, 0);
    for part in s.split('+') {
        let p = part.trim().to_ascii_uppercase();
        match p.as_str() {
            "CTRL" => mods |= MOD_CONTROL,
            "ALT" => mods |= MOD_ALT,
            "SHIFT" => mods |= MOD_SHIFT,
            "WIN" => mods |= MOD_WIN,
            _ => {
                ensure!(key == 0, "Invalid shortcut");
                key = match p.as_str() {
                    "SPACE" => 32,
                    v if v.len() == 1 && v.as_bytes()[0].is_ascii_alphanumeric() => {
                        v.as_bytes()[0] as u32
                    }
                    v if v.starts_with('F') => {
                        let n: u32 = v[1..].parse()?;
                        ensure!((1..=24).contains(&n), "Invalid F key");
                        111 + n
                    }
                    _ => anyhow::bail!("Invalid shortcut key"),
                }
            }
        }
    }
    ensure!(key != 0 && mods != MOD_NOREPEAT, "Use a modifier and key");
    Ok((mods, key))
}
pub fn startup(enabled: bool) -> Result<()> {
    let path = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = wide("RSeekLite");
    let mut key = ptr::null_mut();
    unsafe {
        let err = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            ptr::null(),
            0,
            KEY_SET_VALUE,
            ptr::null(),
            &mut key,
            ptr::null_mut(),
        );
        ensure!(err == 0, "Registry error {err}");
        let err = if enabled {
            let mut command = OsString::from("\"");
            command.push(std::env::current_exe()?);
            command.push("\" --tray");
            if std::env::var_os("RSEEKLITE_HOME").is_some() {
                command.push(" --data-dir \"");
                command.push(config::home()?);
                command.push("\"");
            }
            let data = wide(command);
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        } else {
            RegDeleteValueW(key, name.as_ptr())
        };
        RegCloseKey(key);
        ensure!(err == 0 || (!enabled && err == 2), "Registry error {err}");
    }
    Ok(())
}
const ICON_MSG: u32 = WM_APP + 1;
const SHOW: u32 = WM_APP + 2;
const MENU: u32 = WM_APP + 3;
const RECREATE: u32 = WM_APP + 4;
const RESUME: u32 = WM_APP + 5;
static TASKBAR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // Window and messages belong to this host's message loop; private messages carry no pointers.
    unsafe {
        match msg {
            WM_HOTKEY => {
                PostMessageW(hwnd, SHOW, 0, 0);
                0
            }
            ICON_MSG => {
                match l as u32 {
                    WM_LBUTTONDBLCLK => {
                        PostMessageW(hwnd, SHOW, 0, 0);
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        PostMessageW(hwnd, MENU, 0, 0);
                    }
                    _ => {}
                }
                0
            }
            WM_QUERYENDSESSION => 1,
            WM_ENDSESSION if w != 0 => {
                PostQuitMessage(0);
                0
            }
            WM_DEVICECHANGE | WM_POWERBROADCAST => {
                if msg == WM_DEVICECHANGE || w == 18 {
                    PostMessageW(hwnd, RESUME, 0, 0);
                }
                1
            }
            WM_CLOSE => {
                PostQuitMessage(0);
                0
            }
            _ if msg == TASKBAR.load(std::sync::atomic::Ordering::Relaxed) && msg != 0 => {
                PostMessageW(hwnd, RECREATE, 0, 0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}
fn icon(hwnd: HWND, cmd: u32) {
    unsafe {
        let mut ni: NOTIFYICONDATAW = std::mem::zeroed();
        ni.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        ni.hWnd = hwnd;
        ni.uID = 1;
        ni.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        ni.uCallbackMessage = ICON_MSG;
        ni.hIcon = LoadIconW(GetModuleHandleW(ptr::null()), 101usize as *const u16);
        let tip = wide("RSeekLite");
        ni.szTip[..tip.len()].copy_from_slice(&tip);
        Shell_NotifyIconW(cmd, &ni);
    }
}
unsafe extern "system" fn child_window(hwnd: HWND, l: LPARAM) -> i32 {
    unsafe {
        let spec = &mut *(l as *mut (u32, HWND));
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == spec.0 && IsWindowVisible(hwnd) != 0 && GetWindow(hwnd, GW_OWNER).is_null() {
            spec.1 = hwnd;
            return 0;
        }
        1
    }
}
fn child_hwnd(pid: u32) -> HWND {
    let mut spec = (pid, ptr::null_mut());
    unsafe {
        EnumWindows(Some(child_window), (&mut spec as *mut (u32, HWND)) as isize);
    }
    spec.1
}
fn ui_job(child: &Child) -> Result<OwnedHandle> {
    unsafe {
        let job = owned(CreateJobObjectW(ptr::null(), ptr::null()))?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
            || AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(job)
    }
}

#[cfg(test)]
#[test]
fn closing_the_tray_job_terminates_its_owned_process() {
    use std::os::windows::process::CommandExt;
    let mut process = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 10",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .unwrap();
    let job = ui_job(&process);
    let assigned = job.is_ok();
    drop(job);
    let result = unsafe { WaitForSingleObject(process.as_raw_handle(), 3000) };
    if result != WAIT_OBJECT_0 {
        let _ = process.kill();
    }
    process.wait().unwrap();
    assert!(assigned);
    assert_eq!(result, WAIT_OBJECT_0);
}

struct SearchWindow {
    process: Child,
    job: Option<OwnedHandle>,
}

impl Drop for SearchWindow {
    fn drop(&mut self) {
        if self.process.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        let grace = if signal("ui-quit").is_ok_and(|sent| sent) {
            1500
        } else {
            0
        };
        let gone =
            unsafe { WaitForSingleObject(self.process.as_raw_handle(), grace) } == WAIT_OBJECT_0;
        if !gone {
            drop(self.job.take());
            let _ = self.process.kill();
        }
        let _ = self.process.wait();
    }
}

fn show(child: &mut Option<SearchWindow>) -> Result<()> {
    if let Some(ch) = child
        && ch.process.try_wait()?.is_none()
    {
        let _ = signal("ui-show");
        let h = child_hwnd(ch.process.id());
        if !h.is_null() {
            unsafe {
                ShowWindow(h, SW_RESTORE);
                SetForegroundWindow(h);
            }
        }
        return Ok(());
    }
    let process = Command::new(std::env::current_exe()?)
        .arg("--ui-child")
        .spawn()?;
    let job = ui_job(&process).ok();
    *child = Some(SearchWindow { process, job });
    Ok(())
}
fn menu(hwnd: HWND, ko: bool) -> u32 {
    unsafe {
        let m = CreatePopupMenu();
        if m.is_null() {
            return 0;
        }
        for (id, text) in [
            (
                1,
                if ko {
                    "검색 창 열기"
                } else {
                    "Open search"
                },
            ),
            (
                2,
                if ko {
                    "인덱스 재구축"
                } else {
                    "Rebuild index"
                },
            ),
            (3, if ko { "종료" } else { "Exit" }),
        ] {
            AppendMenuW(m, MF_STRING, id, wide(text).as_ptr());
        }
        let mut p = POINT::default();
        GetCursorPos(&mut p);
        SetForegroundWindow(hwnd);
        let id = TrackPopupMenu(
            m,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            p.x,
            p.y,
            0,
            hwnd,
            ptr::null(),
        );
        DestroyMenu(m);
        id as u32
    }
}
pub fn run(open: bool) -> Result<()> {
    let mut drives = unsafe { GetLogicalDrives() };
    let mut c = Config::load()?;
    fs::create_dir_all(config::home()?)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(config::home()?.join("tray.lock"))?;
    if lock.try_lock().is_err() {
        if open {
            for _ in 0..40 {
                if signal("open")? {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        return Ok(());
    }
    watcher::status("Starting");
    let events = COMMANDS
        .iter()
        .map(|cmd| create_event(cmd))
        .collect::<Result<Vec<_>>>()?;
    let handles = events
        .iter()
        .map(AsRawHandle::as_raw_handle)
        .collect::<Vec<_>>();
    let class = wide("RSeekLiteTrayHost");
    unsafe {
        let instance = GetModuleHandleW(ptr::null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            instance,
            ptr::null(),
        );
        ensure!(!hwnd.is_null(), "Tray window creation failed");
        TASKBAR.store(
            RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            std::sync::atomic::Ordering::Relaxed,
        );
        icon(hwnd, NIM_ADD);
        let register = |s: &str| {
            if let Ok((m, k)) = hotkey(s)
                && RegisterHotKey(hwnd, 1, m, k) == 0
            {
                watcher::status("Global shortcut unavailable");
            }
        };
        register(&c.hotkey);
        let engine = watcher::start();
        // Device broadcasts can arrive before a drive letter has been mounted.
        // Poll just the letter bitmap as a fallback, without opening any volume.
        let mut probe_at = Instant::now() + Duration::from_secs(1);
        let mut settling_until = Instant::now() + Duration::from_secs(10);
        let mut child = None;
        if open {
            show(&mut child)?;
        }
        'host: loop {
            let now = Instant::now();
            if now >= probe_at {
                let current = GetLogicalDrives();
                if current != 0 {
                    if current != drives {
                        settling_until = now + Duration::from_secs(10);
                    }
                    if current != drives || now < settling_until {
                        engine.drives_changed((drives ^ current) | engine.retry_mounts(current));
                        drives = current;
                    }
                }
                probe_at = now + Duration::from_secs(1);
            }
            let wait = MsgWaitForMultipleObjects(
                handles.len() as u32,
                handles.as_ptr(),
                0,
                probe_at.saturating_duration_since(now).as_millis() as u32 + 1,
                QS_ALLINPUT,
            );
            let cmd = match wait {
                WAIT_TIMEOUT => continue,
                0 => "open",
                1 => "quit",
                2 => "rebuild",
                3 => "reload",
                4 => "rescan",
                5 => "hide",
                6 => "preferences",
                7 => "fast",
                8 => {
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        match msg.message {
                            WM_QUIT => break 'host,
                            SHOW => {
                                show(&mut child)?;
                            }
                            MENU => match menu(
                                hwnd,
                                config::korean(&c.language, config::windows_korean()),
                            ) {
                                1 => show(&mut child)?,
                                2 => {
                                    engine.request(EngineCommand::Rebuild);
                                }
                                3 => break 'host,
                                _ => {}
                            },
                            RECREATE => icon(hwnd, NIM_ADD),
                            RESUME => {
                                settling_until = Instant::now() + Duration::from_secs(10);
                                let current = GetLogicalDrives();
                                if current != 0 {
                                    engine.drives_changed(drives ^ current);
                                    drives = current;
                                }
                            }
                            _ => {
                                TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                        }
                    }
                    continue;
                }
                _ => return Err(io::Error::last_os_error().into()),
            };
            match cmd {
                "fast" => engine.request(EngineCommand::Fast),
                "open" => show(&mut child)?,
                "quit" => break,
                "hide" => {
                    let _ = signal("ui-hide");
                }
                "rebuild" => {
                    engine.request(EngineCommand::Rebuild);
                }
                "reload" | "preferences" => {
                    c = Config::load()?;
                    UnregisterHotKey(hwnd, 1);
                    register(&c.hotkey);
                    if cmd == "reload" {
                        engine.request(EngineCommand::Reload);
                    }
                }
                _ => {
                    engine.rescan();
                }
            }
        }
        icon(hwnd, NIM_DELETE);
        UnregisterHotKey(hwnd, 1);
        DestroyWindow(hwnd);
        engine.request(EngineCommand::Stop);
        drop(child);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !engine.join.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        if engine.join.is_finished() {
            engine
                .join
                .join()
                .ok()
                .context("Index engine stopped unexpectedly")?;
        }
        crate::ntfs::service::wait_for_idle_service();
    }
    watcher::status("Stopped");
    Ok(())
}
