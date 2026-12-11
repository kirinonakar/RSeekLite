use super::{ioctl, volume_guid};
use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    mem::offset_of,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt},
    path::Path,
};
use windows_sys::Win32::{Storage::FileSystem::*, System::Ioctl::*};

const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_RAMDISK: u32 = 6;

// A USB SSD can be DRIVE_FIXED. Query the actual device without requesting
// read access to raw data, and drop the volume handle before starting a watch.
pub(crate) fn can_watch(path: &Path) -> bool {
    let name = crate::tray::wide(path);
    let mut mount = vec![0u16; name.len().max(260) + 1];
    // Resolve folder targets too, including volumes mounted below a drive root.
    if unsafe { GetVolumePathNameW(name.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) } == 0 {
        return false;
    }
    let kind = unsafe { GetDriveTypeW(mount.as_ptr()) };
    match kind {
        DRIVE_REMOTE | DRIVE_RAMDISK => true,
        DRIVE_FIXED => {
            let len = mount.iter().position(|&c| c == 0).unwrap_or(mount.len());
            let guid = volume_guid(Path::new(&OsString::from_wide(&mount[..len])));
            let Some(device) = guid.strip_suffix('\\') else {
                return false;
            };
            OpenOptions::new()
                .access_mode(0)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .open(device)
                .is_ok_and(|file| can_keep_device_open(&file))
        }
        _ => false,
    }
}

pub(super) fn can_keep_device_open(file: &File) -> bool {
    // StorageDeviceProperty and PropertyStandardQuery are both zero.
    let query = [0u8; size_of::<STORAGE_PROPERTY_QUERY>()];
    let mut descriptor = [0u8; 1024];
    ioctl(file, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut descriptor)
        .is_ok_and(|n| persistent_device(&descriptor[..n]))
}

fn persistent_device(descriptor: &[u8]) -> bool {
    const BUS: usize = offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType);
    const REMOVABLE: usize = offset_of!(STORAGE_DEVICE_DESCRIPTOR, RemovableMedia);
    // Drivers may return a truncated descriptor. Fall back to timed checks
    // unless we can identify a non-removable device on a known bus.
    let Some(bytes) = descriptor.get(BUS..BUS + 4) else {
        return false;
    };
    let bus = i32::from_le_bytes(bytes.try_into().unwrap());
    descriptor[REMOVABLE] == 0 && bus != BusTypeUnknown && bus != BusTypeUsb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_disks_and_removable_media_never_keep_a_device_handle() {
        let mut data = [0u8; size_of::<STORAGE_DEVICE_DESCRIPTOR>()];
        let bus = offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType);
        assert!(!persistent_device(&data));
        for kind in [BusTypeUsb, BusTypeSata, BusTypeNvme] {
            data[bus..bus + 4].copy_from_slice(&kind.to_le_bytes());
            assert_eq!(persistent_device(&data), kind != BusTypeUsb);
            assert!(!persistent_device(&data[..bus + 3]));
        }
        data[offset_of!(STORAGE_DEVICE_DESCRIPTOR, RemovableMedia)] = 1;
        assert!(!persistent_device(&data));
    }
}
