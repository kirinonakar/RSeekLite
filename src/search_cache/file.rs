use super::{AlternateName, Directory, Entry, Extensions, Names};
use crate::{config, index};
use anyhow::{Context, Result, ensure};
use bytemuck::{Pod, Zeroable};
use memmap2::{Mmap, MmapOptions};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    marker::PhantomData,
    ops::{Deref, Range},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::Win32::{
    Storage::FileSystem::{COMPRESSION_FORMAT_DEFAULT, FILE_SHARE_DELETE, FILE_SHARE_READ},
    System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_COMPRESSION},
};

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Header {
    magic: [u8; 8],
    lengths: [u64; 8],
    attributes: u64,
}

const MAGIC: [u8; 8] = *b"RSLNAME2";
const SUFFIX: &str = ".search-v2-";

pub(super) struct MappedFile {
    bytes: Mmap,
    _file: File,
}

pub(super) enum Data<T: Pod> {
    Owned(Vec<T>),
    Mapped(Arc<MappedFile>, Range<usize>, PhantomData<T>),
}

impl<T: Pod> From<Vec<T>> for Data<T> {
    fn from(values: Vec<T>) -> Self {
        Self::Owned(values)
    }
}

impl<T: Pod> Deref for Data<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match self {
            Self::Owned(values) => values,
            Self::Mapped(map, range, _) => bytemuck::cast_slice(&map.bytes[range.clone()]),
        }
    }
}

impl<T: Pod> Data<T> {
    pub fn vec(&mut self) -> &mut Vec<T> {
        match self {
            Self::Owned(values) => values,
            Self::Mapped(..) => unreachable!("Mapped search data is immutable"),
        }
    }
}

fn version_path(db: &Path, stamp: i64) -> PathBuf {
    db.with_extension(format!("db{SUFFIX}{stamp}"))
}

fn files(db: &Path, suffix: &str) -> impl Iterator<Item = (i64, PathBuf)> {
    let prefix = db
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| format!("{name}{suffix}"));
    db.parent()
        .and_then(|dir| fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .filter_map(move |entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let stamp = name
                .to_str()?
                .strip_prefix(prefix.as_deref()?)?
                .parse()
                .ok()?;
            Some((stamp, entry.path()))
        })
}

pub(super) fn lock(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("db.search-lock"))?)
}

pub(super) fn has_recent_file(db: &Path, revision: i64, limit: i64) -> bool {
    files(db, SUFFIX).any(|(stamp, _)| stamp >= 0 && stamp <= revision && revision - stamp <= limit)
}

pub(super) fn latest(db: &Path, revision: i64, budget: usize) -> Option<(i64, Names)> {
    let (stamp, path) = files(db, SUFFIX)
        .filter(|(stamp, _)| {
            *stamp >= 0 && *stamp <= revision && revision - stamp <= index::SEARCH_CHANGE_WINDOW
        })
        .max_by_key(|(stamp, _)| *stamp)?;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path)
        .ok()?;
    if file.metadata().ok()?.len() > budget as u64 {
        return None;
    }
    read(file).ok().map(|names| (stamp, names))
}

fn read(file: File) -> Result<Names> {
    // Search files are published atomically under immutable, versioned names.
    // The open handle denies concurrent writes for the life of the mapping.
    let map = Arc::new(MappedFile {
        bytes: unsafe { MmapOptions::new().map(&file)? },
        _file: file,
    });
    let header = bytemuck::try_from_bytes::<Header>(
        map.bytes
            .get(..size_of::<Header>())
            .context("Truncated search cache header")?,
    )
    .map_err(|_| anyhow::anyhow!("Invalid search cache header"))?;
    ensure!(
        header.magic == MAGIC && header.attributes <= 1,
        "Unknown search cache format"
    );
    let mut offset = size_of::<Header>();
    let [
        entry_count,
        name_bytes,
        directory_count,
        prefix_bytes,
        alternates,
        alternate_bytes,
        order_count,
        extension_bytes,
    ] = header.lengths;
    let entries = section::<Entry>(&map, &mut offset, entry_count)?;
    let names = section::<u8>(&map, &mut offset, name_bytes)?;
    let directories = section::<Directory>(&map, &mut offset, directory_count)?;
    let prefixes = section::<u8>(&map, &mut offset, prefix_bytes)?;
    let path_names = section::<AlternateName>(&map, &mut offset, alternates)?;
    let path_bytes = section::<u8>(&map, &mut offset, alternate_bytes)?;
    let order = section::<u32>(&map, &mut offset, order_count)?;
    let encoded = section::<u8>(&map, &mut offset, extension_bytes)?;
    let mut remaining: &[u8] = &encoded;
    let mut extensions = Extensions::default();
    while !remaining.is_empty() {
        let (length, rest) = remaining
            .split_first_chunk::<4>()
            .context("Truncated extension length")?;
        let (name, rest) = rest
            .split_at_checked(u32::from_le_bytes(*length) as usize)
            .context("Truncated extension name")?;
        let expected = extensions.names.len() + 1;
        let id = extensions.intern(Some(std::str::from_utf8(name)?))?;
        ensure!(id as usize == expected, "Invalid extension ID");
        remaining = rest;
    }
    ensure!(
        offset <= map.bytes.len() && !directories.is_empty() && order.len() == entries.len(),
        "Invalid search cache lengths"
    );
    let mut last_id = None;
    let mut last_end = 0;
    let mut alternate = path_names.iter();
    for entry in entries.iter() {
        ensure!(
            last_id.is_none_or(|last| entry.id > last)
                && entry.end >= last_end
                && entry.end as usize <= names.len()
                && (entry.directory as usize) < directories.len()
                && entry.extension() as usize <= extensions.names.len(),
            "Invalid search cache entry"
        );
        last_id = Some(entry.id);
        last_end = entry.end;
        if entry.flag(super::ALT_NAME) {
            ensure!(
                alternate.next().is_some_and(|name| name.id == entry.id
                    && name.start <= name.end
                    && name.end as usize <= path_bytes.len()),
                "Invalid alternate name"
            );
        }
    }
    let mut last_end = 0;
    for dir in directories.iter() {
        ensure!(
            dir.end >= last_end && dir.end as usize <= prefixes.len(),
            "Invalid directory prefix"
        );
        last_end = dir.end;
    }
    ensure!(
        alternate.next().is_none() && order.iter().all(|&i| (i as usize) < entries.len()),
        "Invalid search cache order"
    );
    Ok(Names {
        entries,
        names,
        directories,
        prefixes,
        path_names,
        path_bytes,
        extensions,
        stored_attributes: header.attributes == 1,
        path_order: OnceLock::from(order),
    })
}

fn section<T: Pod>(map: &Arc<MappedFile>, offset: &mut usize, count: u64) -> Result<Data<T>> {
    let start = offset.next_multiple_of(8);
    let len = usize::try_from(count)?
        .checked_mul(size_of::<T>())
        .context("Search cache too large")?;
    let end = start.checked_add(len).context("Search cache too large")?;
    ensure!(end <= map.bytes.len(), "Truncated search cache section");
    *offset = end;
    Ok(Data::Mapped(map.clone(), start..end, PhantomData))
}

pub(super) fn save(db: &Path, stamp: i64, names: &Names, cancel: &AtomicBool) -> Result<()> {
    let order = names.path_order.get().context("Search order unavailable")?;
    let path = version_path(db, stamp);
    let mut temp = config::temp_file(db.parent().context("Missing index directory")?)?;
    // The filesystem decompresses pages as they are mapped. Unsupported volumes
    // keep the same file layout and use ordinary uncompressed writes.
    enable_compression(temp.as_file());
    let mut extensions = Vec::new();
    for ext in &names.extensions.names {
        extensions.extend_from_slice(&u32::try_from(ext.len())?.to_le_bytes());
        extensions.extend_from_slice(ext.as_bytes());
    }
    {
        let mut out = BufWriter::new(temp.as_file_mut());
        let header = Header {
            magic: MAGIC,
            lengths: [
                names.entries.len(),
                names.names.len(),
                names.directories.len(),
                names.prefixes.len(),
                names.path_names.len(),
                names.path_bytes.len(),
                order.len(),
                extensions.len(),
            ]
            .map(|len| len as u64),
            attributes: names.stored_attributes.into(),
        };
        out.write_all(bytemuck::bytes_of(&header))?;
        let slices = [
            bytemuck::cast_slice::<_, u8>(&names.entries),
            &names.names,
            bytemuck::cast_slice::<_, u8>(&names.directories),
            &names.prefixes,
            bytemuck::cast_slice::<_, u8>(&names.path_names),
            &names.path_bytes,
            bytemuck::cast_slice::<_, u8>(&order[..]),
            &extensions,
        ];
        for (i, bytes) in slices.into_iter().enumerate() {
            for block in bytes.chunks(8 * 1024 * 1024) {
                ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
                out.write_all(block)?;
            }
            if i + 1 < slices.len() {
                let padding = bytes.len().next_multiple_of(8) - bytes.len();
                out.write_all(&[0; 8][..padding])?;
            }
        }
        out.flush()?;
    }
    temp.as_file().sync_all()?;
    ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
    temp.persist(&path)?;
    for (old, file) in files(db, SUFFIX) {
        if old < stamp {
            let _ = fs::remove_file(file);
        }
    }
    for (_, file) in files(db, ".search-") {
        let _ = fs::remove_file(file);
    }
    Ok(())
}

fn enable_compression(file: &File) {
    let format = COMPRESSION_FORMAT_DEFAULT;
    let mut returned = 0;
    // The handle and buffers remain valid for the synchronous call.
    unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_COMPRESSION,
            (&format as *const u16).cast(),
            size_of::<u16>() as u32,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        );
    }
}
