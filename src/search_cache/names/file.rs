use super::{Directory, Entry, Extensions, Names, extension_bytes};
use crate::{config, index};
use anyhow::{Context, Result, ensure};
use bytemuck::{Pod, Zeroable};
use memmap2::{Mmap, MmapOptions};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    marker::PhantomData,
    ops::{Deref, Range},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Header {
    magic: [u8; 8],
    lengths: [u64; 6],
    attributes: u64,
}

const MAGIC: [u8; 8] = *b"RSLNAME5";
const SUFFIX: &str = ".search-v5-";

pub(in crate::search_cache) struct MappedFile {
    bytes: Mmap,
    _file: File,
}

pub(in crate::search_cache) enum Data<T: Pod> {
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
    pub(super) fn vec(&mut self) -> &mut Vec<T> {
        match self {
            Self::Owned(values) => values,
            Self::Mapped(..) => unreachable!("Mapped search data is immutable"),
        }
    }
}

pub(crate) fn version_path(db: &Path, stamp: i64) -> PathBuf {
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

pub(in crate::search_cache) fn lock(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("db.search-lock"))?)
}

pub(in crate::search_cache) fn has_recent_file(db: &Path, revision: i64, limit: i64) -> bool {
    files(db, SUFFIX).any(|(stamp, _)| stamp >= 0 && stamp <= revision && revision - stamp <= limit)
}

pub(in crate::search_cache) fn latest(
    db: &Path,
    revision: i64,
    budget: usize,
) -> Option<(i64, Names)> {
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
    read(file, budget).ok().map(|names| (stamp, names))
}

fn read(file: File, budget: usize) -> Result<Names> {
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
        original_name_bytes,
        order_count,
        extension_bytes_len,
    ] = header.lengths;
    let entries = section::<Entry>(&map, &mut offset, entry_count)?;
    let names = section::<u8>(&map, &mut offset, name_bytes)?;
    let directories = section::<Directory>(&map, &mut offset, directory_count)?;
    let directory_entries = section::<u32>(&map, &mut offset, directory_count)?;
    let original_names = section::<u8>(&map, &mut offset, original_name_bytes)?;
    let order = section::<u32>(&map, &mut offset, order_count)?;
    let encoded = section::<u8>(&map, &mut offset, extension_bytes_len)?;
    let mut ranges = Vec::new();
    let mut pos = 0usize;
    while pos < encoded.len() {
        let (length, rest) = encoded[pos..]
            .split_first_chunk::<4>()
            .context("Truncated extension length")?;
        let (name, _) = rest
            .split_at_checked(u32::from_le_bytes(*length) as usize)
            .context("Truncated extension name")?;
        std::str::from_utf8(name)?;
        let start = pos + 4;
        pos = start + name.len();
        ranges.push((u32::try_from(start)?, u32::try_from(pos)?));
    }
    ensure!(
        ranges.len() <= 32 * 1024 * 1024 / 64,
        "Extension dictionary exceeds memory budget"
    );
    let bytes = |id| extension_bytes(&encoded, &ranges, id);
    let mut extension_order: Vec<u32> = (1..=ranges.len() as u32).collect();
    extension_order.sort_unstable_by(|&a, &b| bytes(a).cmp(bytes(b)));
    ensure!(
        extension_order
            .windows(2)
            .all(|pair| bytes(pair[0]) != bytes(pair[1])),
        "Duplicate extension"
    );
    let extensions = Extensions::Mapped {
        data: encoded,
        ranges,
        order: extension_order,
    };
    ensure!(
        offset == map.bytes.len() && !directories.is_empty() && order.len() == entries.len(),
        "Invalid search cache lengths"
    );
    let mut last_id = None;
    let mut last_end = 0;
    let mut last_original = 0;
    for entry in entries.iter() {
        ensure!(
            last_id.is_none_or(|last| entry.id > last)
                && entry.end >= last_end
                && entry.end as usize <= names.len()
                && entry.original_end >= last_original
                && entry.original_end as usize <= original_names.len()
                && (entry.directory as usize) < directories.len()
                && entry.extension() as usize <= extensions.len()
                && entry.in_dev_folder <= 1,
            "Invalid search cache entry"
        );
        last_id = Some(entry.id);
        last_end = entry.end;
        last_original = entry.original_end;
    }
    let last = directories.last().unwrap();
    ensure!(
        (last.end as usize)
            .saturating_add(last.original_end as usize)
            .saturating_add(last.folded_end as usize)
            <= budget.saturating_sub(offset),
        "Directory prefixes exceed memory budget"
    );
    let root = &directories[0];
    ensure!(
        root.end == 0 && root.original_end == 0 && root.folded_end == 0,
        "Invalid root"
    );
    ensure!(
        directories.windows(2).all(|pair| {
            pair[0].end <= pair[1].end
                && pair[0].original_end <= pair[1].original_end
                && pair[0].folded_end <= pair[1].folded_end
        }),
        "Invalid directory prefix"
    );
    Ok(Names {
        entries,
        names,
        directories,
        directory_entries,
        prefixes: OnceLock::new(),
        original_prefixes: OnceLock::new(),
        original_names,
        extensions,
        stored_attributes: header.attributes == 1,
        path_order: OnceLock::from(order),
        path_order_checked: OnceLock::new(),
        candidates: Default::default(),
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

pub(in crate::search_cache) fn save(
    db: &Path,
    stamp: i64,
    names: &Names,
    cancel: &AtomicBool,
) -> Result<()> {
    let order = names.path_order().context("Search order unavailable")?;
    let path = version_path(db, stamp);
    let mut temp = config::temp_file(db.parent().context("Missing index directory")?)?;
    // The filesystem decompresses pages as they are mapped. Unsupported volumes
    // keep the same file layout and use ordinary uncompressed writes.
    config::enable_compression(temp.as_file());
    let mut extensions = Vec::new();
    for id in 1..=u32::try_from(names.extensions.len())? {
        let ext = names.extensions.name(id).context("Invalid extension")?;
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
                names.original_names.len(),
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
            bytemuck::cast_slice::<_, u8>(&names.directory_entries),
            &names.original_names,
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
    for prefix in [".search-", ".search-v2-", ".search-v3-", ".search-v4-"] {
        for (_, file) in files(db, prefix) {
            let _ = fs::remove_file(file);
        }
    }
    Ok(())
}
