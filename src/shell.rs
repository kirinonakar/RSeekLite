use crate::tray::wide;
use anyhow::{Result, ensure};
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
    UI::{Controls::Dialogs::*, Shell::*, WindowsAndMessaging::*},
};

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
