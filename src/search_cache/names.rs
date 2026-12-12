//! Packed filename and metadata storage shared by owned and mapped caches.
use super::{MemoryBudget, incremental::Candidates};
use anyhow::{Result, ensure};
use bytemuck::{Pod, Zeroable};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

pub(super) mod file;
mod load;
mod paths;

#[cfg(test)]
mod tests;

use file::Data;

pub(crate) struct Names {
    pub(super) entries: Data<Entry>,
    pub(super) names: Data<u8>,
    directories: Data<Directory>,
    directory_entries: Data<u32>,
    prefixes: OnceLock<Option<Prefixes>>,
    original_prefixes: OnceLock<Vec<u8>>,
    original_names: Data<u8>,
    pub(super) extensions: Extensions,
    pub(super) stored_attributes: bool,
    path_order: OnceLock<Data<u32>>,
    path_order_checked: OnceLock<bool>,
    pub(super) candidates: Mutex<Option<Candidates>>,
}

impl Names {
    fn new(stored_attributes: bool) -> Self {
        Self {
            entries: Vec::new().into(),
            names: Vec::new().into(),
            directories: vec![Directory::zeroed()].into(),
            directory_entries: Vec::new().into(),
            prefixes: OnceLock::from(Some(Prefixes::default())),
            original_prefixes: OnceLock::from(Vec::new()),
            original_names: Vec::new().into(),
            extensions: Extensions::default(),
            stored_attributes,
            path_order: OnceLock::new(),
            path_order_checked: OnceLock::new(),
            candidates: Mutex::default(),
        }
    }

    pub(super) fn position(&self, id: i64) -> Option<usize> {
        self.entries
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
    }

    pub(super) fn name(&self, i: usize) -> &[u8] {
        let start = if i == 0 {
            0
        } else {
            self.entries[i - 1].end as usize
        };
        &self.names[start..self.entries[i].end as usize]
    }

    fn original_override(&self, i: usize) -> &[u8] {
        let start = i.checked_sub(1).map_or(0, |p| self.entries[p].original_end);
        &self.original_names[start as usize..self.entries[i].original_end as usize]
    }

    pub(super) fn original_name(&self, i: usize) -> &[u8] {
        let original = self.original_override(i);
        if original.is_empty() {
            self.name(i)
        } else {
            original
        }
    }
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub(super) struct Entry {
    pub(super) id: i64,
    pub(super) size: i64,
    pub(super) modified: i64,
    pub(super) created: i64,
    pub(super) end: u32,
    original_end: u32,
    pub(super) directory: u32,
    pub(super) attributes: u32,
    flags: u32,
    pub(super) in_dev_folder: u32,
}

impl Entry {
    pub(super) fn flag(&self, bit: u32) -> bool {
        self.flags & bit != 0
    }

    pub(super) fn extension(&self) -> u32 {
        self.flags >> EXTENSION_SHIFT
    }

    fn set_extension(&mut self, id: u32) {
        self.flags = (self.flags & ((1 << EXTENSION_SHIFT) - 1)) | (id << EXTENSION_SHIFT);
    }
}

const ALT_NAME: u32 = 1;
pub(super) const HAS_SIZE: u32 = 2;
pub(super) const HAS_DATE: u32 = 4;
pub(super) const HAS_CREATED: u32 = 8;
const EXTENSION_SHIFT: u32 = 4;

pub(super) enum Extensions {
    Owned {
        ids: HashMap<Arc<str>, u32>,
        names: Vec<Arc<str>>,
        bytes: usize,
    },
    Mapped {
        data: Data<u8>,
        ranges: Vec<(u32, u32)>,
        order: Vec<u32>,
    },
}

impl Default for Extensions {
    fn default() -> Self {
        Self::Owned {
            ids: HashMap::new(),
            names: Vec::new(),
            bytes: 0,
        }
    }
}

impl Extensions {
    fn len(&self) -> usize {
        match self {
            Self::Owned { names, .. } => names.len(),
            Self::Mapped { ranges, .. } => ranges.len(),
        }
    }

    fn intern(&mut self, value: Option<&str>) -> Result<u32> {
        let Some(value) = value else { return Ok(0) };
        let Self::Owned { ids, names, bytes } = self else {
            unreachable!("Mapped extensions are immutable")
        };
        if let Some(&id) = ids.get(value) {
            return Ok(id);
        }
        let id = u32::try_from(names.len() + 1)?;
        ensure!(
            id <= u32::MAX >> EXTENSION_SHIFT,
            "Too many extensions in search cache"
        );
        *bytes += value.len() + 64;
        ensure!(*bytes <= 32 * 1024 * 1024, MemoryBudget);
        let value = Arc::<str>::from(value);
        ids.insert(value.clone(), id);
        names.push(value);
        Ok(id)
    }

    pub(super) fn id(&self, ext: &str) -> Option<u32> {
        match self {
            Self::Owned { ids, .. } => ids.get(ext).copied(),
            Self::Mapped {
                data,
                ranges,
                order,
            } => order
                .binary_search_by(|id| extension_bytes(data, ranges, *id).cmp(ext.as_bytes()))
                .ok()
                .map(|i| order[i]),
        }
    }

    pub(super) fn name(&self, id: u32) -> Option<&str> {
        if id == 0 || id as usize > self.len() {
            return None;
        }
        match self {
            Self::Owned { names, .. } => Some(&names[id as usize - 1]),
            Self::Mapped { data, ranges, .. } => {
                std::str::from_utf8(extension_bytes(data, ranges, id)).ok()
            }
        }
    }
}

fn extension_bytes<'a>(data: &'a [u8], ranges: &[(u32, u32)], id: u32) -> &'a [u8] {
    let (start, end) = ranges[id as usize - 1];
    &data[start as usize..end as usize]
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Directory {
    end: u32,
    original_end: u32,
    folded_end: u32,
    flags: u32,
}

const DIR_EXCLUDED: u32 = 1;
const DIR_DRIVE_SHIFT: u32 = 8;

#[derive(Default)]
struct Prefixes {
    ascii: Vec<u8>,
    folded: Vec<u8>,
}
