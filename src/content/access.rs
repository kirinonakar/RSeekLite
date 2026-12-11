use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs::File,
    io,
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    sync::{Arc, OnceLock, RwLock},
};
use windows_sys::Win32::Storage::{
    CloudFilters::{CF_SYNC_ROOT_BASIC_INFO, CF_SYNC_ROOT_INFO_BASIC, CfGetSyncRootInfoByPath},
    FileSystem::*,
};

const REMOTE_DATA: u32 =
    FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
const CLOUD_ATTRIBUTES: u32 = FILE_ATTRIBUTE_PINNED | FILE_ATTRIBUTE_UNPINNED;
const DRIVE_FIXED: u32 = 3;
// The four provider variant bits in IO_REPARSE_TAG_CLOUD through IO_REPARSE_TAG_CLOUD_F.
const CLOUD_TAG: u32 = 0x9000_001a;
const CLOUD_TAG_VARIANT: u32 = 0x0000_f000;

#[derive(Clone)]
pub(crate) struct SearchRoot {
    pub path: PathBuf,
    resolved: PathBuf,
}

impl SearchRoot {
    pub fn new(path: &Path) -> Result<Self> {
        let path = absolute_path(path)?;
        let directory = open_for_path(&path).context("Open --allow-root")?;
        ensure!(
            directory.metadata()?.is_dir(),
            "--allow-root must be a directory"
        );
        let resolved = final_path(&directory).context("Resolve --allow-root")?;
        Ok(Self { path, resolved })
    }

    pub fn resolve(&self, path: &Path) -> Result<PathBuf> {
        self.check_path(path)?;
        let resolved =
            final_path(&open_for_path(path)?).context("Resolve path within --allow-root")?;
        self.check(&resolved)?;
        Ok(resolved)
    }

    fn check_path(&self, path: &Path) -> Result<()> {
        ensure!(
            crate::index::scope_within(path, &self.path)
                && !path.components().any(|component| {
                    component == Component::ParentDir
                        || matches!(component, Component::Normal(name) if name.to_string_lossy().contains(':'))
                }),
            "Path is outside --allow-root"
        );
        Ok(())
    }

    fn check(&self, resolved: &Path) -> Result<()> {
        ensure!(
            resolved.starts_with(&self.resolved),
            "Path is outside --allow-root"
        );
        Ok(())
    }
}

fn open_for_path(path: &Path) -> io::Result<File> {
    File::options()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL)
        .open(path)
}

pub(crate) fn absolute_path(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "Expected an absolute Windows path");
    let path = std::path::absolute(path)?;
    ensure!(
        matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(
            prefix.kind(),
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..)
        )) && !path.components().any(|part| {
            part == Component::ParentDir
                || matches!(part, Component::Normal(name) if name.to_string_lossy().contains(':'))
        }),
        "Expected a regular Windows path"
    );
    Ok(path)
}

fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buf = vec![0; 260];
    loop {
        // The path and buffer belong to this open handle for the duration of the call.
        let n = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
        } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n < buf.len() {
            return Ok(PathBuf::from(OsString::from_wide(&buf[..n])));
        }
        buf.resize(n + 1, 0);
    }
}

#[derive(Clone, Default)]
struct CloudLocations {
    one_drive: Vec<PathBuf>,
    volumes: Arc<[OnceLock<VolumeKind>; 26]>,
    directories: Arc<RwLock<HashMap<PathBuf, bool>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VolumeKind {
    GoogleDrive,
    Local,
    Other,
}

impl CloudLocations {
    fn new() -> Self {
        Self {
            one_drive: ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
                .into_iter()
                .filter_map(std::env::var_os)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .collect(),
            ..Default::default()
        }
    }

    fn contains(&self, path: &Path) -> bool {
        if self
            .one_drive
            .iter()
            .any(|root| crate::index::scope_within(path, root))
        {
            return true;
        }
        self.volume(path).is_some_and(|volume| {
            volume == VolumeKind::GoogleDrive
                || path
                    .parent()
                    .is_some_and(|parent| self.is_sync_directory(parent))
        })
    }

    fn volume(&self, path: &Path) -> Option<VolumeKind> {
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return None;
        };
        let letter = match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter.to_ascii_uppercase(),
            _ => return None,
        };
        let entry = self.volumes.get(letter.checked_sub(b'A')? as usize)?;
        Some(*entry.get_or_init(|| {
            let drive = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
            let mut label = [0u16; 261];
            let known = unsafe {
                GetVolumeInformationW(
                    drive.as_ptr(),
                    label.as_mut_ptr(),
                    label.len() as u32,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                )
            } != 0;
            // Drive for desktop can report ordinary attributes on a virtual volume.
            if known
                && label
                    .split(|&unit| unit == 0)
                    .next()
                    .is_some_and(|label| label.iter().copied().eq("Google Drive".encode_utf16()))
            {
                VolumeKind::GoogleDrive
            } else if known && unsafe { GetDriveTypeW(drive.as_ptr()) } == DRIVE_FIXED {
                VolumeKind::Local
            } else {
                VolumeKind::Other
            }
        }))
    }

    fn is_sync_directory(&self, directory: &Path) -> bool {
        if let Some(&in_sync_root) = self.directories.read().unwrap().get(directory) {
            return in_sync_root;
        }
        let name = crate::tray::wide(directory);
        let mut info = CF_SYNC_ROOT_BASIC_INFO::default();
        // Windows can report a hydrated cloud file as ordinary. Query its parent for the sync root.
        let in_sync_root = unsafe {
            CfGetSyncRootInfoByPath(
                name.as_ptr(),
                CF_SYNC_ROOT_INFO_BASIC,
                (&mut info as *mut CF_SYNC_ROOT_BASIC_INFO).cast(),
                size_of::<CF_SYNC_ROOT_BASIC_INFO>() as u32,
                std::ptr::null_mut(),
            )
        } == 0;
        let mut directories = self.directories.write().unwrap();
        if directories.len() >= 4096 {
            directories.clear();
        }
        directories.insert(directory.to_owned(), in_sync_root);
        in_sync_root
    }
}

fn ordinary_attributes(path: &Path) -> Option<u32> {
    if !path.is_absolute()
        || !matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(
            prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)
        ))
    {
        return None;
    }
    let wide = crate::tray::wide(path);
    if wide.len() > 260 || wide[..wide.len() - 1].contains(&0) {
        return None;
    }
    // This uses the path directly and avoids opening a separate metadata handle.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    (attrs != INVALID_FILE_ATTRIBUTES
        && attrs & (FILE_ATTRIBUTE_REPARSE_POINT | REMOTE_DATA | CLOUD_ATTRIBUTES) == 0)
        .then_some(attrs)
}

fn attribute_tag(file: &File) -> io::Result<FILE_ATTRIBUTE_TAG_INFO> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // The open handle and output buffer stay valid for the duration of the call.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn handle_attributes(file: &File) -> io::Result<u32> {
    match attribute_tag(file) {
        Ok(info) => Ok(info.FileAttributes),
        Err(_) => Ok(file.metadata()?.file_attributes()),
    }
}

fn open_content(path: &Path, stable: bool, follow: bool) -> io::Result<File> {
    let mut options = File::options();
    let flags = if follow {
        0
    } else {
        FILE_FLAG_OPEN_REPARSE_POINT
    };
    options
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_NO_RECALL | flags);
    if stable {
        options.share_mode(FILE_SHARE_READ);
    }
    options.open(path)
}

fn file_attributes(path: &Path) -> Result<(u32, bool)> {
    if let Some(attributes) = ordinary_attributes(path) {
        return Ok((attributes, false));
    }
    let attributes = std::fs::symlink_metadata(path)?.file_attributes();
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 || attributes & REMOTE_DATA != 0 {
        return Ok((attributes, false));
    }
    // Open the reparse point for attributes without following it or reading its data.
    let metadata = File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL)
        .open(path)?;
    let info = attribute_tag(&metadata)?;
    Ok((
        info.FileAttributes,
        info.ReparseTag & !CLOUD_TAG_VARIANT == CLOUD_TAG,
    ))
}

#[derive(Clone)]
pub(crate) struct ReadPolicy {
    pub document_timeout: std::time::Duration,
    allow_cloud: bool,
    locations: CloudLocations,
    root: Option<Arc<SearchRoot>>,
}

impl Default for ReadPolicy {
    fn default() -> Self {
        Self::new(false, None)
    }
}

impl ReadPolicy {
    pub fn new(allow_cloud: bool, root: Option<Arc<SearchRoot>>) -> Self {
        Self {
            document_timeout: std::time::Duration::from_secs(
                crate::config::Config::DEFAULT_DOCUMENT_TIMEOUT_SECONDS.into(),
            ),
            allow_cloud,
            locations: CloudLocations::new(),
            root,
        }
    }

    pub fn with_cloud(mut self, narrowed: bool) -> Self {
        self.allow_cloud |= narrowed;
        self
    }

    fn inspect(
        &self,
        path: &Path,
        exclude_hidden: bool,
        narrowed: bool,
    ) -> Result<Option<(u32, bool)>> {
        let allow_cloud = self.allow_cloud || narrowed;
        if !allow_cloud && self.locations.contains(path) {
            return Ok(None);
        }
        if let Some(root) = &self.root {
            root.check_path(path)?;
        }
        let (attributes, cloud) = file_attributes(path)?;
        if attributes & REMOTE_DATA != 0
            || (exclude_hidden && attributes & FILE_ATTRIBUTE_HIDDEN != 0)
            || (!allow_cloud && (cloud || attributes & CLOUD_ATTRIBUTES != 0))
        {
            return Ok(None);
        }
        ensure!(
            cloud || attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "Unavailable file"
        );
        if let Some(root) = &self.root {
            root.resolve(path)?;
        }
        Ok(Some((attributes, cloud)))
    }

    pub fn can_read_properties(&self, path: &Path) -> bool {
        self.inspect(path, false, false)
            .is_ok_and(|result| result.is_some())
    }

    pub fn open(
        &self,
        path: &Path,
        exclude_hidden: bool,
        stable: bool,
        narrowed: bool,
    ) -> Result<Option<File>> {
        if self.root.is_none()
            && path.is_absolute()
            && self.locations.volume(path) == Some(VolumeKind::Local)
            && !self.locations.contains(path)
            && let Ok(file) = open_content(path, stable, false)
        {
            // Validate the open handle before reading. Reparse points go through
            // the full inspection before a provider can be followed.
            let attributes = handle_attributes(&file)?;
            if attributes & (REMOTE_DATA | FILE_ATTRIBUTE_DIRECTORY) != 0
                || (exclude_hidden && attributes & FILE_ATTRIBUTE_HIDDEN != 0)
            {
                return Ok(None);
            }
            if attributes & (FILE_ATTRIBUTE_REPARSE_POINT | CLOUD_ATTRIBUTES) == 0 {
                return Ok(Some(file));
            }
        }
        let Some((attributes, cloud)) = self.inspect(path, exclude_hidden, narrowed)? else {
            return Ok(None);
        };
        ensure!(
            attributes & FILE_ATTRIBUTE_DIRECTORY == 0,
            "Unavailable file"
        );
        let file = open_content(path, stable, cloud)?;
        if let Some(root) = &self.root {
            root.check(&final_path(&file)?)?;
        }
        let attributes = handle_attributes(&file)?;
        Ok((attributes & (REMOTE_DATA | FILE_ATTRIBUTE_DIRECTORY) == 0
            && (!exclude_hidden || attributes & FILE_ATTRIBUTE_HIDDEN == 0)
            && (self.allow_cloud || narrowed || attributes & CLOUD_ATTRIBUTES == 0)
            && (cloud || attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0))
            .then_some(file))
    }
}
