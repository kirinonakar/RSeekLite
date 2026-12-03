use crate::{config, tray::wide};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{OsStr, OsString},
    io,
    mem::size_of,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr,
};
use windows::{
    Win32::{
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IDataObject},
            Ole::*,
        },
        UI::Shell::{self as sh, CMINVOKECOMMANDINFO, IContextMenu, IShellItem},
    },
    core::{PCSTR, PCWSTR},
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::Registry::*,
    UI::{Controls::Dialogs::*, Shell::*, WindowsAndMessaging::*},
};

const EXPLORER_SEARCH_MENU: &str = r"Software\Classes\Directory\shell\RSeekLite.Search";

pub fn explorer_search_menu_enabled() -> bool {
    let key = wide(format!(r"{EXPLORER_SEARCH_MENU}\command"));
    let mut bytes = 0;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            ptr::null(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut bytes,
        ) == ERROR_SUCCESS
    }
}

fn explorer_search_command(exe: &Path, home: Option<&Path>) -> OsString {
    let mut command = OsString::from("\"");
    command.push(exe);
    command.push("\" --search-folder \"%1\"");
    if let Some(home) = home {
        command.push(" --data-dir \"");
        command.push(home);
        // A backslash before the closing quote must be doubled in a Windows argument.
        for _ in home
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .rev()
            .take_while(|&&byte| byte == b'\\')
        {
            command.push("\\");
        }
        command.push("\"");
    }
    command
}

pub fn set_explorer_search_menu(enabled: bool, ko: bool) -> Result<()> {
    let exe = enabled.then(std::env::current_exe).transpose()?;
    let home = if enabled && std::env::var_os("RSEEKLITE_HOME").is_some() {
        Some(config::home()?)
    } else {
        None
    };
    let label = if ko {
        "RSeekLite로 검색"
    } else {
        "Search with RSeekLite"
    };
    write_explorer_search_menu(EXPLORER_SEARCH_MENU, exe.as_deref(), home.as_deref(), label)
        .context("Could not update the File Explorer context menu")?;
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            ptr::null(),
            ptr::null(),
        )
    };
    Ok(())
}

fn write_explorer_search_menu(
    key: &str,
    exe: Option<&Path>,
    home: Option<&Path>,
    label: &str,
) -> io::Result<()> {
    let wide_key = wide(key);
    let Some(exe) = exe else {
        let result = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide_key.as_ptr()) };
        return match result {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()),
            error => Err(io::Error::from_raw_os_error(error as i32)),
        };
    };
    let command = explorer_search_command(exe, home);
    let mut icon = OsString::from("\"");
    icon.push(exe);
    icon.push("\",-101");
    let command_key = wide(format!(r"{key}\command"));
    for (subkey, name, value) in [
        (&wide_key, Some("MUIVerb"), OsStr::new(label)),
        (&wide_key, Some("Icon"), icon.as_os_str()),
        (&wide_key, Some("MultiSelectModel"), OsStr::new("Single")),
        (&command_key, None, command.as_os_str()),
    ] {
        let name = name.map(wide);
        let value = wide(value);
        let result = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                name.as_ref().map_or(ptr::null(), |name| name.as_ptr()),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * size_of::<u16>()) as u32,
            )
        };
        if result != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(result as i32));
        }
    }
    Ok(())
}

#[test]
fn explorer_search_verb_registers_a_quoted_windows_command_and_removes_it() {
    let temp = tempfile::tempdir().unwrap();
    let name = temp.path().file_name().unwrap().to_str().unwrap();
    let key = format!(r"Software\RSeekLite.Tests-{name}");
    struct Cleanup<'a>(&'a str);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = write_explorer_search_menu(self.0, None, None, "");
        }
    }
    let _cleanup = Cleanup(&key);
    let read = |key: &str, name: Option<&str>| {
        let key = wide(key);
        let name = name.map(wide);
        let mut data = [0u16; 512];
        let mut bytes = size_of_val(&data) as u32;
        let result = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ref().map_or(ptr::null(), |name| name.as_ptr()),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                data.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        (result == ERROR_SUCCESS).then(|| OsString::from_wide(&data[..bytes as usize / 2 - 1]))
    };
    let exe = Path::new(r"C:\Program Files\RSeekLite\RSeekLite.exe");
    let home = Path::new(r"C:\검색 자료\");
    let folder = r"\\서버\공유\한글 검색 % 폴더";
    let command = explorer_search_command(exe, Some(home));
    let label = "RSeekLite로 검색";
    let command_key = format!(r"{key}\command");
    write_explorer_search_menu(&key, Some(exe), Some(home), label).unwrap();
    assert_eq!(read(&key, Some("MUIVerb")), Some(label.into()));
    assert_eq!(
        read(&key, Some("Icon")),
        Some(r#""C:\Program Files\RSeekLite\RSeekLite.exe",-101"#.into())
    );
    assert_eq!(read(&key, Some("MultiSelectModel")), Some("Single".into()));
    let stored = read(&command_key, None).unwrap();
    assert_eq!(stored, command);

    let line = wide(stored.to_str().unwrap().replace("%1", folder));
    let mut argc = 0;
    let argv = unsafe { CommandLineToArgvW(line.as_ptr(), &mut argc) };
    assert!(!argv.is_null());
    let args: Vec<_> = unsafe {
        let args = std::slice::from_raw_parts(argv, argc as usize)
            .iter()
            .map(|&arg| OsString::from_wide(PCWSTR(arg).as_wide()))
            .collect();
        LocalFree(argv.cast());
        args
    };
    assert_eq!(
        args,
        [
            exe.as_os_str(),
            OsStr::new("--search-folder"),
            OsStr::new(folder),
            OsStr::new("--data-dir"),
            home.as_os_str(),
        ]
    );
    write_explorer_search_menu(&key, None, None, "").unwrap();
    assert_eq!(read(&command_key, None), None);
    assert_eq!(read(&key, Some("Icon")), None);
}

pub fn exec(verb: &str, p: &OsStr, args: Option<&OsStr>) -> Result<()> {
    let arg = args.map(wide);
    let code = unsafe {
        ShellExecuteW(
            GetActiveWindow(),
            wide(verb).as_ptr(),
            wide(p).as_ptr(),
            arg.as_ref().map_or(ptr::null(), |a| a.as_ptr()),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    } as usize;
    ensure!(code > 32, "Shell error {code}");
    Ok(())
}
pub fn location(p: &Path) -> Result<()> {
    unsafe {
        let mut id = ptr::null_mut();
        sh::SHParseDisplayName(PCWSTR(wide(p).as_ptr()), None, &mut id, 0, None)?;
        let res = sh::SHOpenFolderAndSelectItems(id, None, 0);
        CoTaskMemFree(Some(id.cast()));
        res?;
    }
    Ok(())
}
pub fn context(p: &Path, drag: bool) -> Result<()> {
    ensure!(p.try_exists()?, "File no longer exists");
    // COM interfaces and PIDLs stay on the UI STA; RAII releases interfaces after menu/drag returns.
    unsafe {
        let item: IShellItem = sh::SHCreateItemFromParsingName(PCWSTR(wide(p).as_ptr()), None)?;
        let hwnd = GetActiveWindow();
        let owner = windows::Win32::Foundation::HWND(hwnd);
        if drag {
            let data: IDataObject = item.BindToHandler(None, &sh::BHID_DataObject)?;
            sh::SHDoDragDrop(
                Some(owner),
                &data,
                None,
                DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK,
            )?;
            return Ok(());
        }
        let menu: IContextMenu = item.BindToHandler(None, &sh::BHID_SFUIObject)?;
        let h = CreatePopupMenu();
        ensure!(!h.is_null(), "CreatePopupMenu failed");
        let result = (|| -> Result<()> {
            menu.QueryContextMenu(
                windows::Win32::UI::WindowsAndMessaging::HMENU(h),
                0,
                1,
                0x7fff,
                sh::CMF_NORMAL,
            )
            .ok()?;
            let mut pt = POINT::default();
            GetCursorPos(&mut pt);
            let id = TrackPopupMenu(
                h,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                ptr::null(),
            );
            if id > 0 {
                let ci = CMINVOKECOMMANDINFO {
                    cbSize: size_of::<CMINVOKECOMMANDINFO>() as u32,
                    hwnd: owner,
                    lpVerb: PCSTR((id - 1) as usize as *const u8),
                    nShow: SW_SHOWNORMAL,
                    ..Default::default()
                };
                menu.InvokeCommand(&ci)?;
            } else {
                refresh_cursor_after_menu(hwnd);
            }
            Ok(())
        })();
        DestroyMenu(h);
        result
    }
}

fn refresh_cursor_after_menu(hwnd: HWND) {
    // The menu can consume cursor moves, while winit uses the last client
    // position it received to route the next wheel event.
    unsafe {
        let mut cursor = POINT::default();
        let mut client = RECT::default();
        if GetActiveWindow() == hwnd
            && GetCursorPos(&mut cursor) != 0
            && ScreenToClient(hwnd, &mut cursor) != 0
            && GetClientRect(hwnd, &mut client) != 0
            && PtInRect(&client, cursor) != 0
        {
            // WM_MOUSEMOVE encodes the client coordinates as signed 16-bit values.
            let position = u32::from(cursor.x as u16) | (u32::from(cursor.y as u16) << 16);
            SendMessageW(hwnd, WM_MOUSEMOVE, 0, position as LPARAM);
        }
    }
}

pub fn save_path() -> Result<Option<PathBuf>> {
    unsafe {
        let mut name = vec![0u16; 32768];
        let filter = wide("TSV (*.tsv)\0*.tsv\0");
        let ext = wide("tsv");
        let mut dlg = OPENFILENAMEW {
            lStructSize: size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: GetActiveWindow(),
            lpstrFilter: filter.as_ptr(),
            lpstrFile: name.as_mut_ptr(),
            nMaxFile: name.len() as u32,
            lpstrDefExt: ext.as_ptr(),
            Flags: OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST,
            ..Default::default()
        };
        if GetSaveFileNameW(&mut dlg) == 0 {
            let e = CommDlgExtendedError();
            ensure!(e == 0, "Save dialog error {e}");
            return Ok(None);
        }
        Ok(Some(PathBuf::from(OsString::from_wide(
            &name[..name.iter().position(|x| *x == 0).unwrap_or(name.len())],
        ))))
    }
}
pub fn pick_folder(title: &str, initial: Option<&Path>) -> Result<Option<PathBuf>> {
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};

    unsafe {
        let dialog: sh::IFileOpenDialog =
            CoCreateInstance(&sh::FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            dialog.GetOptions()? | sh::FOS_PICKFOLDERS | sh::FOS_FORCEFILESYSTEM | sh::FOS_NOCHANGEDIR,
        )?;
        dialog.SetTitle(PCWSTR(wide(title).as_ptr()))?;
        if let Some(initial) = initial
            && let Ok(folder) = sh::SHCreateItemFromParsingName::<_, _, IShellItem>(
                PCWSTR(wide(initial).as_ptr()),
                None,
            )
        {
            let _ = dialog.SetFolder(&folder);
        }
        match dialog.Show(Some(HWND(GetActiveWindow()))) {
            Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
            result => result?,
        }
        let name = dialog.GetResult()?.GetDisplayName(sh::SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(path))
    }
}
pub fn icon(extension: &str, folder: bool) -> Option<Vec<u8>> {
    unsafe {
        // Ask for a generic type icon. No file is opened and executable icon handlers are avoided.
        let mut info: SHFILEINFOW = std::mem::zeroed();
        let attr = if folder { 16 } else { 128 };
        if SHGetFileInfoW(
            wide(format!("file.{extension}")).as_ptr(),
            attr,
            &mut info,
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
        ) == 0
        {
            return None;
        }
        let dc = CreateCompatibleDC(ptr::null_mut());
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: 16,
            biHeight: -16,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        };
        let mut bits = ptr::null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        let result = if !bmp.is_null() && !dc.is_null() && !bits.is_null() {
            let old = SelectObject(dc, bmp);
            let data = std::slice::from_raw_parts_mut(bits as *mut u8, 1024);
            data.fill(0);
            DrawIconEx(dc, 0, 0, info.hIcon, 16, 16, 0, ptr::null_mut(), DI_NORMAL);
            GdiFlush();
            let mut pixels = data.to_vec();
            for px in pixels.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
            SelectObject(dc, old);
            Some(pixels)
        } else {
            None
        };
        if !bmp.is_null() {
            DeleteObject(bmp);
        }
        if !dc.is_null() {
            DeleteDC(dc);
        }
        DestroyIcon(info.hIcon);
        result
    }
}
pub fn copy(s: String) -> Result<()> {
    clipboard_win::set_clipboard_string(&s)
        .map_err(|e| io::Error::other(format!("Clipboard: {e}")))?;
    Ok(())
}

pub fn elevated_process(args: &OsStr) -> Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    let args = wide(args);
    let exe = wide(std::env::current_exe()?);
    let verb = wide("runas");
    unsafe {
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: verb.as_ptr(),
            lpFile: exe.as_ptr(),
            lpParameters: args.as_ptr(),
            nShow: SW_SHOWNORMAL,
            ..Default::default()
        };
        if ShellExecuteExW(&mut info) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        ensure!(
            !info.hProcess.is_null(),
            "Windows did not return the elevated process handle"
        );
        Ok(OwnedHandle::from_raw_handle(info.hProcess))
    }
}
pub fn elevate(mode: &str) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    let proc = elevated_process(OsStr::new(mode))?;
    unsafe {
        WaitForSingleObject(proc.as_raw_handle(), INFINITE);
        let mut code = 1;
        GetExitCodeProcess(proc.as_raw_handle(), &mut code);
        ensure!(code == 0, "Elevated operation returned {code}");
    }
    Ok(())
}

pub fn font_families() -> Vec<String> {
    use windows_sys::Win32::Graphics::Gdi::*;
    unsafe extern "system" fn add(
        font: *const LOGFONTW,
        _: *const TEXTMETRICW,
        _: u32,
        out: isize,
    ) -> i32 {
        // EnumFontFamiliesExW calls synchronously with a valid LOGFONT for each family.
        let names = unsafe { &mut *(out as *mut std::collections::BTreeSet<String>) };
        let name = unsafe { &(*font).lfFaceName };
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        let family = String::from_utf16_lossy(&name[..end]);
        if !family.is_empty() && !family.starts_with('@') {
            names.insert(family);
        }
        1
    }
    let mut names = std::collections::BTreeSet::new();
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        if !dc.is_null() {
            let filter = LOGFONTW {
                lfCharSet: DEFAULT_CHARSET as u8,
                ..Default::default()
            };
            EnumFontFamiliesExW(dc, &filter, Some(add), &mut names as *mut _ as isize, 0);
            ReleaseDC(std::ptr::null_mut(), dc);
        }
    }
    names.into_iter().collect()
}
