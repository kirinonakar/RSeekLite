use std::{ffi::c_void, ptr::null_mut};
use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExA};

// The fields through szDll from MSVC's delayimp.h.
#[repr(C)]
struct DelayLoadInfo {
    size: u32,
    descriptor: *const c_void,
    import_slot: *mut c_void,
    dll: *const u8,
}

const PRE_LOAD_LIBRARY: u32 = 1;

#[unsafe(no_mangle)]
static __pfnDliNotifyHook2: unsafe extern "system" fn(u32, *const DelayLoadInfo) -> *mut c_void =
    load_system_library;

unsafe extern "system" fn load_system_library(
    notification: u32,
    info: *const DelayLoadInfo,
) -> *mut c_void {
    if notification != PRE_LOAD_LIBRARY {
        return null_mut();
    }
    // All /DELAYLOAD targets are Windows DLLs. Returning null here would let
    // the default helper search the application and working directories.
    let module = unsafe { LoadLibraryExA((*info).dll, null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        std::process::abort();
    }
    module
}

#[cfg(test)]
#[test]
fn resolves_delay_loaded_user32_import() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;

    assert_ne!(unsafe { GetDoubleClickTime() }, 0);
}
