//! Build directory prefixes and path order, expanding mapped paths on demand.
use super::{ALT_NAME, DIR_DRIVE_SHIFT, Directory, Names, Prefixes};
use crate::config::DEVELOPMENT_FOLDERS;
use anyhow::Result;
use std::{
    cmp::Ordering,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

impl Names {
    pub(super) fn push_directory(&mut self, path: &str) -> Result<u32> {
        let path = path.trim_end_matches('\\');
        let prefixes = self.prefixes.get_mut().unwrap().as_mut().unwrap();
        let original = self.original_prefixes.get_mut().unwrap();
        let ascii = &mut prefixes.ascii;
        let start = ascii.len();
        ascii.extend_from_slice(path.as_bytes());
        ascii.push(b'\\');
        ascii[start..].make_ascii_lowercase();
        let lower = &ascii[start..ascii.len() - 1];
        if lower != path.as_bytes() {
            original.extend_from_slice(path.as_bytes());
            original.push(b'\\');
        }
        if !path.is_ascii() {
            let folded = path.to_lowercase();
            if folded.as_bytes() != lower {
                prefixes.folded.extend_from_slice(folded.as_bytes());
                prefixes.folded.push(b'\\');
            }
        }
        let drive = ascii[start..]
            .first_chunk::<2>()
            .map_or(0, |pair| u16::from_le_bytes(*pair));
        let entry = Directory {
            end: u32::try_from(ascii.len())?,
            original_end: u32::try_from(original.len())?,
            folded_end: u32::try_from(prefixes.folded.len())?,
            flags: (u32::from(drive) << DIR_DRIVE_SHIFT)
                | u32::from(dev_path(std::str::from_utf8(lower)?)),
        };
        let slot = u32::try_from(self.directories.len())?;
        self.directories.vec().push(entry);
        Ok(slot)
    }

    pub(in crate::search_cache) fn drive(&self, slot: u32) -> u32 {
        self.directories[slot as usize].flags >> DIR_DRIVE_SHIFT
    }

    pub(in crate::search_cache) fn prepare_path_order(&self, cancel: &AtomicBool) {
        if cancel.load(Relaxed) {
            return;
        }
        self.path_order.get_or_init(|| {
            let mut order: Vec<_> = (0..self.entries.len() as u32).collect();
            order.sort_unstable_by(|&a, &b| {
                self.compare_path(a as usize, self, b as usize)
                    .then(a.cmp(&b))
            });
            let _ = self.path_order_checked.set(true);
            order.into()
        });
    }

    pub(in crate::search_cache) fn path_order(&self) -> Option<&[u32]> {
        let order = self.path_order.get()?;
        // Filename queries need neither the sorted path indices nor their pages.
        self.path_order_checked
            .get_or_init(|| order.iter().all(|&i| (i as usize) < self.entries.len()))
            .then_some(&order[..])
    }

    pub(in crate::search_cache) fn prepare_prefixes(&self) -> bool {
        // A mapped cache stores each directory's filename and parent through its
        // entry. Expand the shared paths once when a search needs path text.
        self.prefixes
            .get_or_init(|| self.expand_prefixes())
            .is_some()
    }

    pub(in crate::search_cache) fn prefixes_initialized(&self) -> bool {
        self.prefixes.get().is_some()
    }

    pub(in crate::search_cache) fn prepare_original_prefixes(&self) {
        self.original_prefixes
            .get_or_init(|| self.expand_original_prefixes());
    }

    fn expand_prefixes(&self) -> Option<Prefixes> {
        let last = self.directories.last()?;
        let mut prefixes = Prefixes {
            ascii: Vec::with_capacity(last.end as usize),
            folded: Vec::with_capacity(last.folded_end as usize),
        };
        for (slot, &entry) in self.directory_entries.iter().enumerate().skip(1) {
            let i = entry as usize;
            let entry = self.entries.get(i)?;
            let parent = entry.directory as usize;
            if parent >= slot || entry.attributes & 16 == 0 {
                return None;
            }
            let normalized = trim_backslashes(self.name(i));
            let alternate = entry.flag(ALT_NAME);
            let name = if alternate {
                trim_backslashes(self.original_name(i))
            } else {
                normalized
            };
            let ascii = self.prefix_range(slot, |d| d.end).len();
            let original = self.prefix_range(slot, |d| d.original_end).len();
            let folded = self.prefix_range(slot, |d| d.folded_end).len();
            let parent_ascii = self.prefix_range(parent, |d| d.end);
            if ascii != parent_ascii.len() + name.len() + 1 || (original != 0 && original != ascii)
            {
                return None;
            }
            prefixes.ascii.extend_from_within(parent_ascii.clone());
            let component = prefixes.ascii.len();
            prefixes.ascii.extend_from_slice(name);
            if alternate {
                prefixes.ascii[component..].make_ascii_lowercase();
            }
            prefixes.ascii.push(b'\\');
            if folded != 0 {
                let parent_folded = self.prefix_range(parent, |d| d.folded_end);
                let parent_len = if parent_folded.is_empty() {
                    parent_ascii.len()
                } else {
                    parent_folded.len()
                };
                if folded != parent_len + normalized.len() + 1 {
                    return None;
                }
                append_prefix(
                    &mut prefixes.folded,
                    parent_folded,
                    &prefixes.ascii[parent_ascii],
                    normalized,
                );
            }
        }
        Some(prefixes)
    }

    fn expand_original_prefixes(&self) -> Vec<u8> {
        let mut original =
            Vec::with_capacity(self.directories.last().unwrap().original_end as usize);
        for (slot, &i) in self.directory_entries.iter().enumerate().skip(1) {
            if !self.prefix_range(slot, |d| d.original_end).is_empty() {
                let i = i as usize;
                let parent = self.entries[i].directory as usize;
                append_prefix(
                    &mut original,
                    self.prefix_range(parent, |d| d.original_end),
                    &self.prefixes().ascii[self.prefix_range(parent, |d| d.end)],
                    trim_backslashes(self.original_name(i)),
                );
            }
        }
        original
    }

    pub(super) fn prefixes(&self) -> &Prefixes {
        self.prefixes.get().and_then(Option::as_ref).unwrap()
    }

    fn prefix_range(&self, slot: usize, end: impl Fn(&Directory) -> u32) -> std::ops::Range<usize> {
        let start = slot.checked_sub(1).map_or(0, |i| end(&self.directories[i]));
        start as usize..end(&self.directories[slot]) as usize
    }

    pub(in crate::search_cache) fn prefix(&self, slot: u32) -> &[u8] {
        &self.prefixes().ascii[self.prefix_range(slot as usize, |d| d.end)]
    }

    pub(in crate::search_cache) fn original_prefix(&self, slot: u32) -> &[u8] {
        let range = self.prefix_range(slot as usize, |d| d.original_end);
        if range.is_empty() {
            self.prefix(slot)
        } else {
            &self.original_prefixes.get().unwrap()[range]
        }
    }

    pub(in crate::search_cache) fn folded_prefix(&self, slot: u32) -> &[u8] {
        let range = self.prefix_range(slot as usize, |d| d.folded_end);
        if range.is_empty() {
            self.prefix(slot)
        } else {
            &self.prefixes().folded[range]
        }
    }

    pub(in crate::search_cache) fn compare_path(
        &self,
        a: usize,
        other: &Self,
        b: usize,
    ) -> Ordering {
        let left = self.entries[a].directory;
        let right = other.entries[b].directory;
        let alternate = self.entries[a].flag(ALT_NAME) || other.entries[b].flag(ALT_NAME);
        let an = if alternate {
            self.original_name(a)
        } else {
            self.name(a)
        };
        let bn = if alternate {
            other.original_name(b)
        } else {
            other.name(b)
        };
        if left == right && std::ptr::eq(self, other) {
            return if alternate {
                an.iter()
                    .map(u8::to_ascii_lowercase)
                    .cmp(bn.iter().map(u8::to_ascii_lowercase))
            } else {
                an.cmp(bn)
            };
        }
        let ap = self.prefix(left);
        let bp = other.prefix(right);
        let common = ap.len().min(bp.len());
        ap[..common].cmp(&bp[..common]).then_with(|| {
            let left = ap[common..].iter().chain(an);
            let right = bp[common..].iter().chain(bn);
            if alternate {
                left.map(u8::to_ascii_lowercase)
                    .cmp(right.map(u8::to_ascii_lowercase))
            } else {
                left.cmp(right)
            }
        })
    }
}

fn trim_backslashes(mut name: &[u8]) -> &[u8] {
    while let Some(prefix) = name.strip_suffix(b"\\") {
        name = prefix;
    }
    name
}

fn append_prefix(bytes: &mut Vec<u8>, parent: std::ops::Range<usize>, ascii: &[u8], name: &[u8]) {
    if parent.is_empty() {
        bytes.extend_from_slice(ascii);
    } else {
        bytes.extend_from_within(parent);
    }
    bytes.extend_from_slice(name);
    bytes.push(b'\\');
}

pub(super) fn dev_path(path: &str) -> bool {
    path.split(['\\', '/'])
        .any(|part| DEVELOPMENT_FOLDERS.contains(&part))
}
