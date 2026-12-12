//! Collect scoped matches and merge base and overlay results in the requested order.
use super::View;
use crate::{
    index,
    search::{self, Options},
    search_cache::{
        Names, Query,
        incremental::LiteralQuery,
        names::{HAS_DATE, HAS_SIZE},
        predicate::{MatchScratch, Predicate, SelectedTypes},
    },
};
use anyhow::{Result, ensure};
use rusqlite::Connection;
use std::{
    cmp::Ordering,
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

impl View {
    pub fn stream(
        &self,
        db: &Connection,
        query: &Query,
        options: &Options,
        cancel: &AtomicBool,
        first_batch: usize,
        limit: Option<u64>,
        mut emit: impl FnMut(i64) -> Result<()>,
    ) -> Result<bool> {
        if options.exclude_hidden && !self.base.stored_attributes {
            return Ok(false);
        }
        if limit == Some(0) {
            return Ok(true);
        }
        if !query.prepare_paths(&self.base, options) {
            return Ok(false);
        }
        let filter = Predicate::new(query, options);
        let root_folder = options
            .allow_root
            .as_ref()
            .filter(|_| options.folder.is_none() && !filter.has_prefilter());
        let mut root_membership = if let Some(root) = &options.allow_root
            && root_folder.is_none()
        {
            let anchors = index::scope_roots(db, &root.path)?
                .into_iter()
                .map(|(id, _)| id.to_string())
                .collect::<Vec<_>>()
                .join(",");
            if anchors.is_empty() {
                return Ok(true);
            }
            // Check indexed ancestry only for result candidates. This uses the
            // same directory anchors as the SQL plan, even on case-sensitive volumes.
            Some(db.prepare_cached(&format!(
                "WITH RECURSIVE ancestors(id) AS (
                    VALUES(?1)
                    UNION SELECT f.parent FROM ancestors a JOIN files f ON f.id=a.id WHERE f.parent!=0
                )
                SELECT EXISTS(SELECT 1 FROM ancestors WHERE id IN ({anchors}))"
            ))?)
        } else {
            None
        };
        let mut remaining = limit.unwrap_or(u64::MAX);
        let mut parents = HashMap::new();
        let mut send = |id| {
            if let Some(root) = &options.allow_root {
                if let Some(membership) = &mut root_membership
                    && !membership.query_row([id], |row| row.get::<_, bool>(0))?
                {
                    return Ok(true);
                }
                if parents.len() >= 1024 {
                    parents.clear();
                }
                let path = search::page_path(db, id, &mut parents)?;
                if root.resolve(&path).is_err() {
                    return Ok(true);
                }
            }
            emit(id)?;
            remaining -= 1;
            Ok::<_, anyhow::Error>(remaining > 0)
        };
        let (base, delta) = if let Some(folder) = &options.folder {
            self.collect_folder(db, folder, false, &filter, cancel)?
        } else if let Some(root) = root_folder {
            // Broad searches can visit just the indexed subtree. Selective terms
            // can use the mapped filename scan below without a per-row SQL lookup.
            self.collect_folder(db, &root.path, true, &filter, cancel)?
        } else {
            let shadowed = self
                .overlay
                .as_ref()
                .map_or(&[][..], |overlay| overlay.shadowed.as_slice());
            let delta = if let Some(overlay) = &self.overlay {
                filter.collect(&overlay.names, &[], cancel)?
            } else {
                Vec::new()
            };
            if !filter.has_prefilter()
                && options.sort == "path"
                && let Some(order) = self.base.path_order()
            {
                if !delta.is_empty() && !self.base.prepare_prefixes() {
                    return Ok(false);
                }
                let types = SelectedTypes::new(&query.types, &self.base.extensions);
                let mut excluded = Vec::new();
                let mut path = MatchScratch::default();
                if !shadowed.is_empty() {
                    excluded.resize(self.base.entries.len(), false);
                    for &i in shadowed {
                        excluded[i] = true;
                    }
                }
                // With only filters selected, the stored order can emit matches
                // immediately without a full scan before the first page.
                self.stream_ordered(
                    if types.empty() { &[] } else { order },
                    delta,
                    options,
                    cancel,
                    |i| {
                        excluded.get(i).copied() != Some(true)
                            && types.matches(&self.base.entries[i])
                            && filter.matches(&self.base, i, &mut path)
                    },
                    send,
                )?;
                return Ok(true);
            }
            let base = if let Some(key) = LiteralQuery::new(self.revision, query, options) {
                self.base
                    .collect_incremental(key, &filter, shadowed, cancel)?
            } else {
                filter.collect(&self.base, shadowed, cancel)?
            };
            (base, delta)
        };
        if base.is_empty() && delta.is_empty() {
            return Ok(true);
        }
        if options.sort == "path"
            && (base.len() > 16_384
                || (base.len() > 1 && delta.is_empty() && !self.base.prefixes_initialized()))
            && let Some(order) = self.base.path_order()
        {
            if !delta.is_empty() && !self.base.prepare_prefixes() {
                return Ok(false);
            }
            let mut matched = vec![false; self.base.entries.len()];
            for index in base {
                matched[index as usize] = true;
            }
            self.stream_ordered(order, delta, options, cancel, |i| matched[i], send)?;
            return Ok(true);
        }

        let overlay = self
            .overlay
            .as_ref()
            .map_or(self.base.as_ref(), |overlay| &overlay.names);
        let decode = |position| {
            let (i, changed) = position;
            (if changed { overlay } else { self.base.as_ref() }, i)
        };
        let mut matches: Vec<_> = base
            .into_iter()
            .map(|i| (i, false))
            .chain(delta.into_iter().map(|i| (i, true)))
            .map(|(i, changed)| {
                let (names, _) = decode((i, changed));
                let relevance = query.relevance.as_ref().map_or(0, |ranking| {
                    let name = if options.case {
                        names.original_name(i as usize)
                    } else {
                        names.name(i as usize)
                    };
                    std::str::from_utf8(name).map_or(4, |name| ranking.score(name))
                });
                (i, changed, relevance)
            })
            .collect();
        if options.sort == "path" && matches.len() > 1 && !self.base.prepare_prefixes() {
            return Ok(false);
        }
        let compare_matches =
            |&(a, a_changed, ar): &(u32, bool, u8), &(b, b_changed, br): &(u32, bool, u8)| {
                let score = if options.desc {
                    br.cmp(&ar)
                } else {
                    ar.cmp(&br)
                };
                score.then_with(|| {
                    let (left, a) = decode((a, a_changed));
                    let (right, b) = decode((b, b_changed));
                    compare(left, a, right, b, options)
                })
            };
        let first_batch = first_batch
            .min(matches.len())
            .min(limit.unwrap_or(u64::MAX) as usize);
        if first_batch < matches.len() {
            matches.select_nth_unstable_by(first_batch, compare_matches);
        }
        let (first, rest) = matches.split_at_mut(first_batch);
        for batch in [first, rest] {
            ensure!(!cancel.load(Relaxed), "Cancelled");
            batch.sort_unstable_by(compare_matches);
            for &(i, changed, _) in batch.iter() {
                ensure!(!cancel.load(Relaxed), "Cancelled");
                let (names, i) = decode((i, changed));
                if !send(names.entries[i as usize].id)? {
                    return Ok(true);
                }
            }
        }
        Ok(true)
    }

    fn collect_folder(
        &self,
        db: &Connection,
        folder: &std::path::Path,
        include_folder: bool,
        filter: &Predicate<'_>,
        cancel: &AtomicBool,
    ) -> Result<(Vec<u32>, Vec<u32>)> {
        let mut base = Vec::new();
        let mut delta = Vec::new();
        let base_types = SelectedTypes::new(filter.types, &self.base.extensions);
        let delta_types = self
            .overlay
            .as_ref()
            .map(|overlay| SelectedTypes::new(filter.types, &overlay.names.extensions));
        if base_types.empty() && delta_types.as_ref().is_none_or(SelectedTypes::empty) {
            return Ok((base, delta));
        }
        let mut scratch = MatchScratch::default();
        search::folder_candidates(db, folder, include_folder, |id| {
            ensure!(!cancel.load(Relaxed), "Cancelled");
            if let Some((names, i)) = self.find(id) {
                let (types, output) = if std::ptr::eq(names, self.base.as_ref()) {
                    (&base_types, &mut base)
                } else {
                    (delta_types.as_ref().unwrap(), &mut delta)
                };
                if types.matches(&names.entries[i]) && filter.matches(names, i, &mut scratch) {
                    output.push(i as u32);
                }
            }
            Ok(())
        })?;
        Ok((base, delta))
    }

    fn stream_ordered(
        &self,
        order: &[u32],
        mut delta: Vec<u32>,
        options: &Options,
        cancel: &AtomicBool,
        mut matches: impl FnMut(usize) -> bool,
        mut send: impl FnMut(i64) -> Result<bool>,
    ) -> Result<()> {
        let overlay = self.overlay.as_ref().map(|overlay| &overlay.names);
        if let Some(overlay) = overlay {
            delta.sort_unstable_by(|&a, &b| compare(overlay, a, overlay, b, options));
        }
        let mut delta = delta.into_iter().peekable();
        for offset in 0..order.len() {
            if offset % 4096 == 0 {
                ensure!(!cancel.load(Relaxed), "Cancelled");
            }
            let i = order[if options.desc {
                order.len() - offset - 1
            } else {
                offset
            }];
            if !matches(i as usize) {
                continue;
            }
            if let Some(overlay) = overlay {
                while let Some(&j) = delta.peek()
                    && compare(overlay, j, &self.base, i, options).is_lt()
                {
                    if !send(overlay.entries[j as usize].id)? {
                        return Ok(());
                    }
                    delta.next();
                }
            }
            if !send(self.base.entries[i as usize].id)? {
                return Ok(());
            }
        }
        if let Some(overlay) = overlay {
            for j in delta {
                if !send(overlay.entries[j as usize].id)? {
                    break;
                }
            }
        }
        Ok(())
    }
}

fn compare(left: &Names, a: u32, right: &Names, b: u32, options: &Options) -> Ordering {
    let (a, b) = (a as usize, b as usize);
    let ae = &left.entries[a];
    let be = &right.entries[b];
    let order = match options.sort.as_str() {
        "path" => left.compare_path(a, right, b),
        "size" => ae
            .flag(HAS_SIZE)
            .then_some(ae.size)
            .cmp(&be.flag(HAS_SIZE).then_some(be.size)),
        "date" => ae
            .flag(HAS_DATE)
            .then_some(ae.modified)
            .cmp(&be.flag(HAS_DATE).then_some(be.modified)),
        _ => left.name(a).cmp(right.name(b)),
    }
    .then(ae.id.cmp(&be.id));
    if options.desc { order.reverse() } else { order }
}
