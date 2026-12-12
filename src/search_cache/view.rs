//! Merge a shared base with changes from the reader's SQLite snapshot.
use super::{
    Names, Query,
    predicate::{MatchScratch, Predicate},
};
use crate::{index, search::Options};
use anyhow::Result;
use rusqlite::Connection;
use std::sync::Arc;

mod stream;

#[derive(Clone)]
pub(super) struct Base {
    pub(super) revision: i64,
    pub(super) names: Arc<Names>,
}

pub(super) const MAX_OVERLAY: usize = 16_384;

pub(super) struct Overlay {
    ids: Vec<i64>,
    shadowed: Vec<usize>,
    names: Names,
}

#[derive(Clone)]
pub(crate) struct View {
    pub(super) base: Arc<Names>,
    pub(super) overlay: Option<Arc<Overlay>>,
    pub revision: i64,
}

impl View {
    pub(super) fn count(&self) -> u64 {
        let mut count = self.base.entries.len();
        if let Some(overlay) = &self.overlay {
            count = count - overlay.shadowed.len() + overlay.names.entries.len();
        }
        count as u64
    }

    pub(super) fn with_changes(
        base: &Base,
        db: &Connection,
        revision: i64,
        previous: Option<&Self>,
    ) -> Result<Option<Self>> {
        let overlay = if base.revision == revision {
            None
        } else {
            let previous = previous
                .filter(|view| view.revision <= revision && Arc::ptr_eq(&view.base, &base.names));
            let since = previous.map_or(base.revision, |view| view.revision);
            let Some(updates) = changed_ids(db, since, revision)? else {
                return Ok(None);
            };
            let previous = previous.and_then(|view| view.overlay.as_deref());
            let mut ids = updates.clone();
            if let Some(previous) = previous {
                ids.extend_from_slice(&previous.ids);
                ids.sort_unstable();
                ids.dedup();
            }
            if ids.len() > MAX_OVERLAY || revision - base.revision > index::SEARCH_CHANGE_WINDOW {
                return Ok(None);
            }
            let shadowed = ids
                .iter()
                .filter_map(|&id| base.names.position(id))
                .collect();
            Some(Arc::new(Overlay {
                names: Names::load_changes(
                    db,
                    &ids,
                    previous.map(|overlay| &overlay.names),
                    &updates,
                    base.names.stored_attributes,
                )?,
                ids,
                shadowed,
            }))
        };
        Ok(Some(Self {
            base: base.names.clone(),
            overlay,
            revision,
        }))
    }

    pub(super) fn find(&self, id: i64) -> Option<(&Names, usize)> {
        if let Some(overlay) = &self.overlay
            && overlay.ids.binary_search(&id).is_ok()
        {
            return overlay.names.position(id).map(|i| (&overlay.names, i));
        }
        self.base.position(id).map(|i| (self.base.as_ref(), i))
    }

    pub fn affects_results(
        &self,
        old: &Self,
        db: &Connection,
        query: &Query,
        options: &Options,
    ) -> Result<bool> {
        if self.revision == old.revision {
            return Ok(false);
        }
        if options.folder.is_some() || (options.exclude_hidden && !self.base.stored_attributes) {
            return Ok(true);
        }
        if !query.prepare_paths(&self.base, options) || !query.prepare_paths(&old.base, options) {
            return Ok(true);
        }
        let Some(ids) = changed_ids(db, old.revision, self.revision)? else {
            return Ok(true);
        };
        let filter = Predicate::new(query, options);
        let mut path = MatchScratch::default();
        Ok(ids.into_iter().any(|id| {
            [old.find(id), self.find(id)]
                .into_iter()
                .flatten()
                .any(|(names, i)| {
                    let entry = &names.entries[i];
                    let types = &query.types;
                    let allowed = if entry.attributes & 16 != 0 {
                        types.folders
                    } else {
                        types.files
                            || names.extensions.name(entry.extension()).is_some_and(|ext| {
                                types.extensions.iter().any(|selected| selected == ext)
                            })
                    };
                    allowed && filter.matches(names, i, &mut path)
                })
        }))
    }
}

fn changed_ids(db: &Connection, previous: i64, revision: i64) -> Result<Option<Vec<i64>>> {
    if previous > revision || revision - previous > index::SEARCH_CHANGE_WINDOW {
        return Ok(None);
    }
    let mut stmt = db.prepare(
        "WITH RECURSIVE subtree(id) AS (
            SELECT id FROM search_changes WHERE seq>?1 AND subtree!=0
            UNION
            SELECT f.id FROM subtree s JOIN files f ON f.parent=s.id
            LIMIT ?2
         )
         SELECT id FROM search_changes WHERE seq>?1 UNION SELECT id FROM subtree ORDER BY id LIMIT ?2",
    )?;
    let ids = stmt
        .query_map((previous, MAX_OVERLAY + 1), |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((ids.len() <= MAX_OVERLAY).then_some(ids))
}
