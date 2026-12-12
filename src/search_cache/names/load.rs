//! Read a full index or changed rows into owned storage.
use super::{
    ALT_NAME, DIR_EXCLUDED, Directory, Entry, HAS_CREATED, HAS_DATE, HAS_SIZE, MemoryBudget, Names,
    paths::dev_path,
};
use crate::index;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, types::ValueRef};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

impl Names {
    pub(in crate::search_cache) fn load(
        db: &Connection,
        count: usize,
        cancel: &AtomicBool,
        budget: usize,
    ) -> Result<Self> {
        ensure!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))?
                == index::VERSION,
            "Search cache requires the current index format"
        );
        let entry_bytes = count.saturating_mul(size_of::<Entry>() + size_of::<u32>());
        ensure!(entry_bytes < budget, MemoryBudget);
        let mut cache = Self::new(index::has_stored_attributes(db)?);
        let mut slots = HashMap::from([(0, 0)]);
        let mut directory_bytes = 0usize;
        let mut dirs = db.prepare(
            "WITH RECURSIVE dirs(id,path) AS (
                 SELECT 0,''
                 UNION ALL
                 SELECT f.id, CASE WHEN f.parent=0 THEN f.name
                                   ELSE rtrim(d.path, '\\') || '\\' || f.name END
                 FROM dirs d JOIN files f ON f.parent=d.id WHERE (f.attr&16)!=0
             )
             SELECT id, path FROM dirs WHERE id!=0",
        )?;
        let mut rows = dirs.query([])?;
        while let Some(row) = rows.next()? {
            ensure!(!cancel.load(Relaxed), "Cancelled");
            let id: i64 = row.get(0)?;
            let path = row.get_ref(1)?.as_str()?;
            let slot = cache.push_directory(path)?;
            let prefixes = cache.prefixes();
            directory_bytes = prefixes.ascii.len()
                + cache.original_prefixes.get().unwrap().len()
                + prefixes.folded.len()
                + cache.directories.len() * (size_of::<Directory>() + size_of::<u32>() + 48);
            ensure!(directory_bytes < budget - entry_bytes, MemoryBudget);
            slots.insert(id, slot);
        }
        drop(rows);
        drop(dirs);

        cache
            .directory_entries
            .vec()
            .resize(cache.directories.len(), 0);
        cache.entries.vec().try_reserve_exact(count)?;
        let name_budget = (budget - entry_bytes - directory_bytes).min(u32::MAX as usize);
        cache
            .names
            .vec()
            .try_reserve_exact(count.saturating_mul(18).min(name_budget))?;
        let mut stmt = db.prepare(
            "SELECT id,parent,attr,raw,display,norm,size,mtime,ext,ctime FROM files ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if cache.entries.len() % 4096 == 0 {
                ensure!(!cancel.load(Relaxed), "Cancelled");
            }
            if row.get::<_, u32>(2)? & 16 != 0 {
                let id: i64 = row.get(0)?;
                let slot = *slots.get(&id).context("Missing directory")?;
                cache.directory_entries.vec()[slot as usize] = u32::try_from(cache.entries.len())?;
            }
            let parent: i64 = row.get(1)?;
            let directory = *slots
                .get(&parent)
                .ok_or_else(|| anyhow::anyhow!("Missing parent"))?;
            cache.push_row(row, directory, name_budget)?;
        }
        Ok(cache)
    }

    pub(in crate::search_cache) fn load_changes(
        db: &Connection,
        ids: &[i64],
        previous: Option<&Self>,
        updates: &[i64],
        stored_attributes: bool,
    ) -> Result<Self> {
        let mut names = Self::new(stored_attributes);
        let mut slots = HashMap::from([(0, 0)]);
        let mut stmt = db.prepare(
            "SELECT id,parent,attr,raw,display,norm,size,mtime,ext,ctime FROM files WHERE id=?",
        )?;
        let mut ancestors =
            db.prepare("SELECT parent,name FROM files WHERE id=? AND (attr&16)!=0")?;
        let mut old_directories = HashMap::from([(0, 0)]);
        let mut updates = updates.iter().copied().peekable();
        for &id in ids {
            if updates.next_if_eq(&id).is_none()
                && let Some(old) = previous
            {
                if let Some(i) = old.position(id) {
                    names.copy_entry(old, i, &mut old_directories)?;
                }
                continue;
            }
            let mut rows = stmt.query([id])?;
            let Some(row) = rows.next()? else { continue };
            let parent: i64 = row.get(1)?;
            let directory = names.directory(parent, &mut slots, &mut ancestors)?;
            names.push_row(row, directory, 128 * 1024 * 1024)?;
        }
        Ok(names)
    }

    fn copy_entry(
        &mut self,
        old: &Self,
        i: usize,
        directories: &mut HashMap<u32, u32>,
    ) -> Result<()> {
        let mut entry = old.entries[i];
        entry.set_extension(
            self.extensions
                .intern(old.extensions.name(entry.extension()))?,
        );
        entry.directory = match directories.entry(entry.directory) {
            std::collections::hash_map::Entry::Occupied(slot) => *slot.get(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let previous = *slot.key();
                let next =
                    self.push_directory(std::str::from_utf8(old.original_prefix(previous))?)?;
                *slot.insert(next)
            }
        };
        self.names.vec().extend_from_slice(old.name(i));
        entry.end = u32::try_from(self.names.len())?;
        self.original_names
            .vec()
            .extend_from_slice(old.original_override(i));
        entry.original_end = u32::try_from(self.original_names.len())?;
        self.entries.vec().push(entry);
        Ok(())
    }

    fn directory(
        &mut self,
        id: i64,
        known: &mut HashMap<i64, u32>,
        ancestors: &mut rusqlite::Statement<'_>,
    ) -> Result<u32> {
        let mut parents = Vec::new();
        let mut current = id;
        while !known.contains_key(&current) {
            ensure!(parents.len() < 16384, "Invalid parent chain");
            let (parent, name): (i64, String) =
                ancestors.query_row([current], |row| Ok((row.get(0)?, row.get(1)?)))?;
            parents.push((current, name));
            current = parent;
        }
        let mut slot = known[&current];
        let mut prefix = self.original_prefix(slot).to_vec();
        while let Some((id, name)) = parents.pop() {
            prefix.extend_from_slice(name.trim_end_matches('\\').as_bytes());
            slot = self.push_directory(std::str::from_utf8(&prefix)?)?;
            prefix.push(b'\\');
            known.insert(id, slot);
        }
        Ok(slot)
    }

    fn push_row(
        &mut self,
        row: &rusqlite::Row<'_>,
        directory: u32,
        name_budget: usize,
    ) -> Result<()> {
        let name = match row.get_ref(4)? {
            ValueRef::Text(display) => display,
            _ => row.get_ref(3)?.as_blob()?,
        };
        let normalized = match row.get_ref(5)? {
            ValueRef::Text(folded) => Some(folded),
            _ => None,
        };
        let id = row.get(0)?;
        let names = self.names.vec();
        let start = names.len();
        let folded = normalized.unwrap_or(name);
        let end = start + folded.len();
        if end > names.capacity() {
            let capacity = (names.capacity() + (names.capacity() / 4).max(1024 * 1024))
                .max(end)
                .min(name_budget.saturating_sub(self.original_names.len()));
            ensure!(capacity >= end, MemoryBudget);
            names.try_reserve_exact(capacity - names.len())?;
        }
        names.extend_from_slice(folded);
        if normalized.is_none() {
            names[start..end].make_ascii_lowercase();
        }
        let attributes: u32 = row.get(2)?;
        let in_dev_folder = self.directories[directory as usize].flags & DIR_EXCLUDED != 0
            || (attributes & 16 != 0
                && std::str::from_utf8(&names[start..end]).is_ok_and(dev_path));
        let differs = names[start..end] != *name;
        ensure!(
            self.original_names.len() + if differs { name.len() } else { 0 } <= name_budget - end,
            MemoryBudget
        );
        if differs {
            self.original_names.vec().extend_from_slice(name);
        }
        let size: Option<i64> = row.get(6)?;
        let modified: Option<i64> = row.get(7)?;
        let created: Option<i64> = row.get(9)?;
        let extension = match row.get_ref(8)? {
            ValueRef::Null => None,
            value => Some(value.as_str()?),
        };
        let mut entry = Entry {
            id,
            size: size.unwrap_or_default(),
            modified: modified.unwrap_or_default(),
            created: created.unwrap_or_default(),
            end: u32::try_from(end)?,
            original_end: u32::try_from(self.original_names.len())?,
            directory,
            attributes,
            flags: u32::from(normalized.is_some()) * ALT_NAME
                | u32::from(size.is_some()) * HAS_SIZE
                | u32::from(modified.is_some()) * HAS_DATE
                | u32::from(created.is_some()) * HAS_CREATED,
            in_dev_folder: in_dev_folder.into(),
        };
        entry.set_extension(self.extensions.intern(extension)?);
        self.entries.vec().push(entry);
        Ok(())
    }
}
