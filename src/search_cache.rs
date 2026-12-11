use crate::{
    config::{Config, DEVELOPMENT_FOLDERS},
    index,
    search::{self, FileTypes, Options},
};
use anyhow::{Context, Result, ensure};
use bytemuck::{Pod, Zeroable};
use memchr::memmem::Finder;
use rusqlite::{Connection, types::ValueRef};
use std::{
    cmp::Ordering,
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{
            AtomicBool, AtomicU64,
            Ordering::{AcqRel, Acquire, Relaxed, Release},
        },
    },
    time::{Duration, Instant},
};

mod file;
use file::Data;
pub(crate) use file::version_path as saved_mapping_path;

pub(crate) struct Cache {
    pub path: PathBuf,
    stopped: AtomicBool,
    loading: AtomicBool,
    requested: AtomicBool,
    published: AtomicU64,
    state: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    base: Option<Base>,
    view: Option<View>,
    reported: Option<i64>,
    retry_at: Option<Instant>,
}

#[derive(Debug)]
struct MemoryBudget;

impl std::fmt::Display for MemoryBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Search cache exceeds memory budget")
    }
}
impl std::error::Error for MemoryBudget {}

const MAX_OVERLAY: usize = 16_384;

struct Overlay {
    ids: Vec<i64>,
    shadowed: Vec<usize>,
    names: Names,
}

#[derive(Clone)]
pub(crate) struct View {
    base: Arc<Names>,
    overlay: Option<Arc<Overlay>>,
    pub revision: i64,
}

impl View {
    fn count(&self) -> u64 {
        let mut count = self.base.entries.len();
        if let Some(overlay) = &self.overlay {
            count = count - overlay.shadowed.len() + overlay.names.entries.len();
        }
        count as u64
    }

    fn with_changes(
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
                    previous,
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

    fn find(&self, id: i64) -> Option<(&Names, usize)> {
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
        if !self.base.prepare_query_paths(query, options)
            || !old.base.prepare_query_paths(query, options)
        {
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
        if !self.base.prepare_query_paths(query, options) {
            return Ok(false);
        }
        let filter = Predicate::new(query, options);
        let root_folder = options.allow_root.as_ref().filter(|_| {
            options.folder.is_none() && query.narrow.is_none() && filter.initials.is_none()
        });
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
            if query.narrow.is_none()
                && filter.initials.is_none()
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
                || (base.len() > 1 && delta.is_empty() && self.base.prefixes.get().is_none()))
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

struct Predicate<'a> {
    options: &'a Options,
    types: &'a FileTypes,
    groups: Vec<Vec<CompiledTerm<'a>>>,
    narrow: Option<Finder<'a>>,
    initials: Option<&'a search::HangulInitials>,
}

struct CompiledTerm<'a> {
    term: &'a Term,
    matcher: Option<Matcher<'a>>,
}

enum Matcher<'a> {
    Literal(Finder<'a>),
    Pattern(&'a regex::Regex, Option<Finder<'a>>),
}

impl<'a> Predicate<'a> {
    fn new(query: &'a Query, options: &'a Options) -> Self {
        let initials = if let [group] = query.groups.as_slice() {
            group.iter().find_map(|term| match &term.test {
                Test::Initials(initials) if !term.invert => Some(initials),
                _ => None,
            })
        } else {
            None
        };
        let groups = query
            .groups
            .iter()
            .map(|group| {
                group
                    .iter()
                    .map(|term| {
                        let matcher = match &term.test {
                            Test::Text(Pattern::Literal(text)) => {
                                Some(Matcher::Literal(Finder::new(text.as_bytes())))
                            }
                            Test::Text(Pattern::Regex {
                                regex,
                                edge,
                                interior,
                            }) => {
                                let required = interior.as_ref().or(edge.as_ref())
                                    .map(|text| Finder::new(text.as_bytes()));
                                Some(Matcher::Pattern(regex, required))
                            }
                            _ => None,
                        };
                        CompiledTerm { term, matcher }
                    })
                    .collect()
            })
            .collect();
        Self {
            options,
            types: &query.types,
            groups,
            narrow: query
                .narrow
                .as_ref()
                .map(|text| Finder::new(text.as_bytes())),
            initials,
        }
    }

    fn matches(&self, names: &Names, i: usize, scratch: &mut MatchScratch) -> bool {
        let entry = &names.entries[i];
        (!self.options.exclude_hidden || entry.attributes & 2 == 0)
            && (!self.options.exclude_dev || entry.in_dev_folder == 0)
            && (self.groups.is_empty()
                || self.groups.iter().any(|group| {
                    group.iter().all(|condition| {
                        self.test(condition, names, i, scratch) == Some(!condition.term.invert)
                    })
                }))
    }

    fn test(
        &self,
        condition: &CompiledTerm<'_>,
        names: &Names,
        i: usize,
        scratch: &mut MatchScratch,
    ) -> Option<bool> {
        let term = condition.term;
        let entry = &names.entries[i];
        if term
            .directory
            .is_some_and(|directory| directory != (entry.attributes & 16 != 0))
        {
            return Some(false);
        }
        let extension = match &term.extensions {
            Some(extensions) => Some(
                names
                    .extensions
                    .name(entry.extension())
                    .is_some_and(|ext| extensions.iter().any(|wanted| wanted == ext)),
            ),
            None => Some(true),
        };
        if extension == Some(false) {
            return Some(false);
        }
        let value = match (&term.test, &condition.matcher) {
            (Test::Any, _) => Some(true),
            (Test::Text(_), Some(matcher)) => {
                Some(self.text(matcher, term.path, names, i, scratch))
            }
            (Test::Initials(pattern), _) => Some(pattern.matches(names.name(i))),
            (Test::Size(test), _) => test.matches(entry.flag(HAS_SIZE).then_some(entry.size)),
            (Test::Date { created, dates }, _) => {
                let (flag, stamp) = if *created {
                    (HAS_CREATED, entry.created)
                } else {
                    (HAS_DATE, entry.modified)
                };
                dates.matches(entry.flag(flag).then_some(stamp))
            }
            (Test::Attribute(bit, enabled), _) => Some((entry.attributes & bit != 0) == *enabled),
            (Test::Attributes(mask), _) => Some(entry.attributes & mask == *mask),
            (Test::Drive(drive), _) => {
                if entry.directory != 0
                    && let Some(pair) = ascii_drive(drive)
                {
                    Some(names.directories[entry.directory as usize].flags >> DIR_DRIVE_SHIFT == pair)
                } else {
                    let prefix = if entry.directory == 0 {
                        names.original_name(i)
                    } else {
                        names.prefix(entry.directory)
                    };
                    Some(matches_drive(prefix, drive))
                }
            }
            (Test::Text(_), None) => unreachable!(),
        };
        if value == Some(false) {
            value
        } else {
            extension.and(value)
        }
    }

    fn text(
        &self,
        matcher: &Matcher<'_>,
        path: bool,
        names: &Names,
        i: usize,
        scratch: &mut MatchScratch,
    ) -> bool {
        let directory = names.entries[i].directory;
        match matcher {
            Matcher::Literal(finder) => {
                let (name, prefix) = if self.options.case {
                    (
                        names.original_name(i),
                        path.then(|| names.original_prefix(directory)),
                    )
                } else {
                    (names.name(i), path.then(|| names.folded_prefix(directory)))
                };
                finder.find(name).is_some()
                    || prefix.is_some_and(|prefix| {
                        finder.find(prefix).is_some()
                            || matches_boundary(finder, prefix, name, &mut scratch.boundary)
                    })
            }
            Matcher::Pattern(regex, required) => {
                if required.as_ref().is_some_and(|finder| finder.find(names.name(i)).is_none()) {
                    return false;
                }
                let name = names.original_name(i);
                let value = if path {
                    scratch.full_path(names.original_prefix(directory), name)
                } else {
                    name
                };
                std::str::from_utf8(value).is_ok_and(|value| regex.is_match(value))
            }
        }
    }

    fn collect(&self, names: &Names, shadowed: &[usize], cancel: &AtomicBool) -> Result<Vec<u32>> {
        let types = SelectedTypes::new(self.types, &names.extensions);
        let mut found = Vec::new();
        let mut path = MatchScratch::default();
        if types.empty() {
            return Ok(found);
        }
        let mut start = 0;
        let finder = self.name_finder(&names.names);
        if names.entries.len() >= 4096 && (finder.is_some() || self.initials.is_some()) {
            let find = |bytes: &[u8]| {
                if let Some(finder) = finder {
                    finder
                        .find(bytes)
                        .map(|start| start..start + finder.needle().len())
                } else {
                    self.initials.and_then(|pattern| pattern.find(bytes))
                }
            };
            // Scan contiguous name bytes for selective terms. Verify the hit fits
            // inside one filename, then skip to the next filename.
            let mut offset = 0;
            let mut block_start = 0;
            for attempt in 0usize.. {
                if attempt > 0 && attempt % 4096 == 0 {
                    // Dense matches cost less in a sequential entry scan than
                    // in repeated binary searches through the entry offsets.
                    if start - block_start < 4096 * 64 {
                        break;
                    }
                    block_start = start;
                }
                if attempt % 64 == 0 {
                    ensure!(!cancel.load(Relaxed), "Cancelled");
                }
                let Some(hit) = find(&names.names[offset..]) else {
                    return Ok(found);
                };
                let end = hit.end + offset;
                let hit = hit.start + offset;
                let i = start
                    + names.entries[start..].partition_point(|entry| (entry.end as usize) <= hit);
                offset = names.entries[i].end as usize;
                start = i + 1;
                if end <= offset
                    && shadowed.binary_search(&i).is_err()
                    && types.matches(&names.entries[i])
                    && self.matches(names, i, &mut path)
                {
                    found.push(i as u32);
                }
            }
        }
        let mut shadowed = shadowed[shadowed.partition_point(|&i| i < start)..]
            .iter()
            .copied()
            .peekable();
        for i in start..names.entries.len() {
            if i % 4096 == 0 {
                ensure!(!cancel.load(Relaxed), "Cancelled");
            }
            if shadowed.next_if_eq(&i).is_none()
                && types.matches(&names.entries[i])
                && self.matches(names, i, &mut path)
            {
                found.push(i as u32);
            }
        }
        Ok(found)
    }

    fn name_finder(&self, names: &[u8]) -> Option<&Finder<'a>> {
        let edge = self.narrow.as_ref()?;
        if self.options.regex
            && let [group] = self.groups.as_slice()
            && let [term] = group.as_slice()
            && let Some(Matcher::Pattern(_, Some(interior))) = &term.matcher
            && edge.needle() != interior.needle()
        {
            // A short required literal can be rarer than an extension. Sample
            // only to pick a starting point; both literals are mandatory.
            let sample = 16 * 1024;
            let hits = |finder: &Finder<'_>| {
                [0, names.len() / 2, names.len().saturating_sub(sample)]
                    .into_iter()
                    .map(|i| finder.find_iter(&names[i..(i + sample).min(names.len())]).count())
                    .sum::<usize>()
            };
            if hits(interior) < hits(edge) {
                return Some(interior);
            }
        }
        Some(edge)
    }
}

#[derive(Default)]
struct MatchScratch {
    path: Vec<u8>,
    prefix: Option<(*const u8, usize)>,
    boundary: Vec<u8>,
}

impl MatchScratch {
    fn full_path(&mut self, prefix: &[u8], name: &[u8]) -> &[u8] {
        let key = (prefix.as_ptr(), prefix.len());
        if self.prefix == Some(key) {
            self.path.truncate(prefix.len());
        } else {
            self.path.clear();
            self.path.extend_from_slice(prefix);
            self.prefix = Some(key);
        }
        self.path.extend_from_slice(name);
        &self.path
    }
}

fn matches_boundary(finder: &Finder<'_>, prefix: &[u8], name: &[u8], path: &mut Vec<u8>) -> bool {
    let needle = finder.needle();
    if !needle.contains(&b'\\') || prefix.is_empty() {
        return false;
    }
    // The prefix ends in a backslash. Only the bytes next to that join can
    // match across it, after both complete segments have been checked.
    let overlap = needle.len() - 1;
    path.clear();
    path.extend_from_slice(&prefix[prefix.len().saturating_sub(overlap)..]);
    path.extend_from_slice(&name[..name.len().min(overlap)]);
    finder.find(path).is_some()
}

fn matches_drive(prefix: &[u8], drive: &str) -> bool {
    if drive.len() == 2 && drive.is_ascii() {
        return prefix
            .get(..2)
            .is_some_and(|p| p.eq_ignore_ascii_case(drive.as_bytes()));
    }
    std::str::from_utf8(prefix).is_ok_and(|path| {
        let end = path.char_indices().nth(2).map_or(path.len(), |(i, _)| i);
        path[..end].eq_ignore_ascii_case(drive)
    })
}

fn ascii_drive(drive: &str) -> Option<u32> {
    let pair: [u8; 2] = drive.as_bytes().try_into().ok()?;
    pair.is_ascii().then(|| u16::from_le_bytes(pair).into())
}

pub(crate) struct Query {
    groups: Vec<Vec<Term>>,
    narrow: Option<String>,
    types: FileTypes,
    relevance: Option<search::NameRelevance>,
    pub date_anchor: Option<chrono::NaiveDate>,
}

struct Term {
    invert: bool,
    directory: Option<bool>,
    extensions: Option<Vec<String>>,
    path: bool,
    test: Test,
}

enum Test {
    Any,
    Text(Pattern),
    Initials(search::HangulInitials),
    Size(search::values::NumericTest),
    Date {
        created: bool,
        dates: search::values::NumericTest,
    },
    Attribute(u32, bool),
    Attributes(u32),
    Drive(String),
}

enum Pattern {
    Literal(String),
    Regex {
        regex: regex::Regex,
        edge: Option<String>,
        interior: Option<String>,
    },
}

fn regex_prefilters(regex: &regex::Regex, case: bool) -> (Option<String>, Option<String>) {
    use regex_syntax::hir::{Class, HirKind};
    use regex_syntax::hir::literal::{ExtractKind, Extractor};
    let Ok(hir) = regex_syntax::ParserBuilder::new()
        .case_insensitive(!case)
        .build()
        .parse(regex.as_str()) else {
            return (None, None);
        };
    let edge = [ExtractKind::Prefix, ExtractKind::Suffix]
        .into_iter()
        .filter_map(|kind| {
            // Only a prefix or suffix shared by every regex alternative is
            // mandatory. Non-ASCII case folding is left to the regex itself.
            let prefix = kind.is_prefix();
            let candidates = Extractor::new().kind(kind).limit_total(128).extract(&hir);
            let (first, rest) = candidates.literals()?.split_first()?;
            let first = first.as_bytes();
            let mut len = first.len();
            for literal in rest {
                let other = literal.as_bytes();
                let equal = |(a, b): &(&u8, &u8)| a.is_ascii() && a.eq_ignore_ascii_case(b);
                len = if prefix {
                    first.iter().zip(other).take(len).take_while(equal).count()
                } else {
                    first
                        .iter()
                        .rev()
                        .zip(other.iter().rev())
                        .take(len)
                        .take_while(equal)
                        .count()
                };
                if len < 3 {
                    return None;
                }
            }
            let literal = if prefix {
                &first[..len]
            } else {
                &first[first.len() - len..]
            };
            (literal.len() >= 3 && literal.is_ascii()).then(|| {
                literal
                    .iter()
                    .map(|byte| byte.to_ascii_lowercase() as char)
                    .collect()
            })
        })
        .max_by_key(String::len);

    let mut interior = String::new();
    if let HirKind::Concat(parts) = hir.kind() {
        // Anchors do not turn an edge literal into a separate interior needle.
        let is_text = |part: &regex_syntax::hir::Hir| !matches!(part.kind(), HirKind::Look(_));
        let span = parts.iter().position(is_text).unwrap_or(0)
            ..parts.iter().rposition(is_text).map_or(0, |i| i + 1);
        let mut run = String::new();
        let mut start = 0;
        for (i, part) in parts[span].iter().enumerate() {
            match part.kind() {
                HirKind::Literal(literal) if literal.0.is_ascii() => {
                    run.extend(literal.0.iter().map(|byte| byte.to_ascii_lowercase() as char));
                    continue;
                }
                HirKind::Class(Class::Unicode(class)) => {
                    let ranges = class.ranges();
                    if let Some(first) = ranges.first() {
                        let folded = first.start().to_ascii_lowercase();
                        if folded.is_ascii() && ranges.iter().all(|range| {
                            range.start() == range.end() && range.start().to_ascii_lowercase() == folded
                        }) {
                            run.push(folded);
                            continue;
                        }
                    }
                }
                _ => {}
            }
            if start > 0 && run.len() > interior.len() {
                std::mem::swap(&mut run, &mut interior);
            }
            run.clear();
            start = i + 1;
        }
    }
    (edge, (interior.len() >= 2).then_some(interior))
}

impl Term {
    fn compile(token: &str, invert: bool, options: &Options) -> Result<Self> {
        let mut term = Self {
            invert,
            directory: None,
            extensions: None,
            path: options.path
                || (!options.regex
                    && (token.contains('\\')
                        || token.as_bytes().get(1) == Some(&b':')
                            && token.as_bytes()[0].is_ascii_alphabetic())),
            test: Test::Any,
        };
        let mut value = token;
        if !options.regex
            && let Some((key, argument)) = search::query_key(token)
        {
            let key = search::query_key_name(key);
            match key.as_str() {
                "ext" => {
                    ensure!(
                        !options.case
                            && !argument.contains(['*', '?'])
                            && argument.split(';').all(|ext| !ext.is_empty()),
                        "Extension pattern requires SQLite"
                    );
                    term.directory = Some(false);
                    term.extensions = Some(search::query_extensions(argument).collect());
                    return Ok(term);
                }
                "file" | "folder" => {
                    ensure!(
                        search::query_key(argument).is_none(),
                        "Chained search modifier requires SQLite"
                    );
                    term.directory = Some(key.eq_ignore_ascii_case("folder"));
                    if argument.is_empty() {
                        return Ok(term);
                    }
                    value = argument;
                }
                "path" | "name" => {
                    ensure!(
                        key == "name" || search::query_key(argument).is_none(),
                        "Chained path modifier requires SQLite"
                    );
                    term.path = key == "path";
                    value = argument;
                }
                "initial" => {
                    term.test = Test::Initials(search::HangulInitials::new(argument)?);
                    return Ok(term);
                }
                "drive" => {
                    term.test = Test::Drive(search::drive_prefix(argument));
                    return Ok(term);
                }
                "size" => {
                    term.test = Test::Size(search::values::sizes(argument)?);
                    return Ok(term);
                }
                "dm" | "dc" => {
                    let dates = search::values::dates(argument)?;
                    ensure!(!dates.rolling, "Rolling date range");
                    term.test = Test::Date {
                        created: key == "dc",
                        dates,
                    };
                    return Ok(term);
                }
                "attributes" => {
                    term.test = Test::Attributes(search::values::attributes(argument)?);
                    return Ok(term);
                }
                "hidden" | "system" => {
                    let bit = if key.eq_ignore_ascii_case("hidden") {
                        2
                    } else {
                        4
                    };
                    term.test = Test::Attribute(bit, search::attribute_enabled(argument)?);
                    return Ok(term);
                }
                _ => anyhow::bail!("Search function requires SQLite"),
            }
        }
        term.test = Test::Text(if let Some(regex) = search::text_pattern(value, options)? {
            if !term.path
                && !options.regex
                && let Some(ext) = search::wildcard_extension(value)
            {
                term.extensions = Some(vec![ext.to_lowercase()]);
            }
            let (edge, interior) = if term.path {
                (None, None)
            } else {
                regex_prefilters(&regex, options.case)
            };
            Pattern::Regex { regex, edge, interior }
        } else {
            Pattern::Literal(if options.case {
                value.to_owned()
            } else {
                value.to_lowercase()
            })
        });
        Ok(term)
    }
}

struct SelectedTypes {
    files: bool,
    folders: bool,
    extensions: Vec<bool>,
}

impl SelectedTypes {
    fn new(types: &FileTypes, dictionary: &Extensions) -> Self {
        let mut extensions = Vec::new();
        if !types.files {
            for ext in &types.extensions {
                if let Some(id) = dictionary.id(ext) {
                    let id = id as usize;
                    if id >= extensions.len() {
                        extensions.resize(id + 1, false);
                    }
                    extensions[id] = true;
                }
            }
        }
        Self {
            files: types.files,
            folders: types.folders,
            extensions,
        }
    }

    fn empty(&self) -> bool {
        !self.files && !self.folders && self.extensions.is_empty()
    }

    fn matches(&self, entry: &Entry) -> bool {
        if entry.attributes & 16 != 0 {
            self.folders
        } else {
            self.files || self.extensions.get(entry.extension() as usize) == Some(&true)
        }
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

#[derive(Clone)]
struct Base {
    revision: i64,
    names: Arc<Names>,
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

impl Cache {
    pub fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            stopped: AtomicBool::new(false),
            loading: AtomicBool::new(false),
            requested: AtomicBool::new(false),
            published: AtomicU64::new(0),
            state: Mutex::default(),
        })
    }

    pub fn stop(&self) {
        self.stopped.store(true, Relaxed);
    }

    pub fn publication(&self) -> u64 {
        self.published.load(Acquire)
    }

    pub fn retry_due(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .retry_at
            .is_some_and(|at| Instant::now() >= at)
    }

    pub fn warm(self: &Arc<Self>, config: Config, report: fn(&Arc<Self>, u64, &Connection)) {
        self.requested.store(true, Release);
        if self.stopped.load(Relaxed) || self.loading.swap(true, AcqRel) {
            return;
        }
        let cache = self.clone();
        std::thread::spawn(move || {
            let _cleanup = index::ReaderCleanup(&config);
            loop {
                cache.requested.store(false, Release);
                let before = cache.publication();
                if cache.load(&config, report).is_err() && before == cache.publication() {
                    // Failures opening the reader or locking the cache can occur
                    // before Names::load sets a more specific retry time.
                    let mut state = cache.state.lock().unwrap();
                    let at = Instant::now() + Duration::from_secs(2);
                    state.retry_at = Some(state.retry_at.map_or(at, |current| current.max(at)));
                }
                cache.loading.store(false, Release);
                if cache.stopped.load(Relaxed)
                    || !cache.requested.load(Acquire)
                    || cache.loading.swap(true, AcqRel)
                {
                    break;
                }
            }
        });
    }

    fn load(
        self: &Arc<Self>,
        config: &Config,
        report: impl FnOnce(&Arc<Self>, u64, &Connection),
    ) -> Result<()> {
        self.load_with_budget(config, memory_budget(config), report)
    }

    fn load_with_budget(
        self: &Arc<Self>,
        config: &Config,
        budget: usize,
        report: impl FnOnce(&Arc<Self>, u64, &Connection),
    ) -> Result<()> {
        let report_once = |revision: Option<i64>, count, db: &Connection| {
            let mut state = self.state.lock().unwrap();
            if revision.is_none() || state.reported != revision {
                state.reported = revision;
                drop(state);
                report(self, count, db);
            }
        };
        let mut db = index::reader_at(config, &self.path)?;
        let mut revision = pin_snapshot(&db)?;
        if let Some(stamp) = revision {
            if let Some(view) = self.existing_view(&db, stamp)? {
                self.state.lock().unwrap().retry_at = None;
                report_once(revision, view.count(), &db);
                return Ok(());
            }
            if let Some(view) = self.open_file(&db, stamp, budget)? {
                report_once(revision, view.count(), &db);
                return Ok(());
            }
            // A new revision still needs a fresh count during the cooldown.
            let state = self.state.lock().unwrap();
            if state.retry_at.is_some_and(|at| Instant::now() < at) {
                if state.reported != revision {
                    drop(state);
                    let count = db.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
                    report_once(revision, count, &db);
                }
                return Ok(());
            }
        }

        // Only one process builds the reusable file. Release the read snapshot
        // while waiting so the writer can checkpoint the WAL.
        let build_lock = if revision.is_some() {
            file::lock(&self.path).ok()
        } else {
            None
        };
        let build_lock = if let Some(lock) = build_lock {
            drop(db);
            loop {
                ensure!(!self.stopped.load(Relaxed), "Cancelled");
                match lock.try_lock() {
                    Ok(()) => break,
                    Err(std::fs::TryLockError::WouldBlock) => {
                        std::thread::sleep(std::time::Duration::from_millis(35))
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            db = index::reader_at(config, &self.path)?;
            revision = pin_snapshot(&db)?;
            if let Some(stamp) = revision
                && let Some(view) = self.open_file(&db, stamp, budget)?
            {
                report_once(revision, view.count(), &db);
                return Ok(());
            }
            Some(lock)
        } else {
            None
        };
        db.progress_handler(
            4096,
            Some({
                let cache = self.clone();
                move || cache.stopped.load(Relaxed)
            }),
        );
        let count: u64 = db.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
        report_once(revision, count, &db);
        let Some(stamp) = revision else { return Ok(()) };
        if self.stopped.load(Relaxed) {
            return Ok(());
        }
        let names =
            Names::load(&db, count as usize, &self.stopped, budget).inspect_err(|error| {
                let memory =
                    error.is::<MemoryBudget>() || error.is::<std::collections::TryReserveError>();
                let delay = Duration::from_secs(if memory { 60 } else { 2 });
                self.state.lock().unwrap().retry_at = Some(Instant::now() + delay);
            })?;
        drop(db);
        let names = Arc::new(names);
        self.publish(
            Base {
                revision: stamp,
                names: names.clone(),
            },
            None,
        );
        names.prepare_path_order(&self.stopped);
        if build_lock.is_some() && !self.stopped.load(Relaxed) {
            file::save(&self.path, stamp, &names, &self.stopped)?;
        }
        Ok(())
    }

    fn open_file(&self, db: &Connection, revision: i64, budget: usize) -> Result<Option<View>> {
        let Some((stamp, names)) = file::latest(&self.path, revision, budget) else {
            return Ok(None);
        };
        let base = Base {
            revision: stamp,
            names: Arc::new(names),
        };
        let view = View::with_changes(&base, db, revision, None)?;
        if let Some(view) = &view {
            self.publish(base, Some(view.clone()));
        }
        Ok(view)
    }

    fn publish(&self, base: Base, view: Option<View>) {
        if !self.stopped.load(Relaxed) {
            let mut state = self.state.lock().unwrap();
            state.retry_at = None;
            state.base = Some(base);
            state.view = view;
            self.published.fetch_add(1, Release);
        }
    }

    fn existing_view(&self, db: &Connection, revision: i64) -> Result<Option<View>> {
        let state = self.state.lock().unwrap();
        if let Some(view) = &state.view
            && view.revision == revision
        {
            return Ok(Some(view.clone()));
        }
        let Some(base) = state.base.clone() else {
            return Ok(None);
        };
        let previous = state.view.clone();
        drop(state);
        let view = View::with_changes(&base, db, revision, previous.as_ref())?;
        if let Some(view) = &view {
            let mut state = self.state.lock().unwrap();
            if state
                .base
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&current.names, &base.names))
                && state
                    .view
                    .as_ref()
                    .is_none_or(|current| current.revision < revision)
            {
                state.view = Some(view.clone());
            }
        }
        Ok(view)
    }

    pub(crate) fn saved_view(&self, db: &Connection, config: &Config) -> Option<View> {
        let revision = index::search_revision(db).ok()??;
        self.existing_view(db, revision).ok().flatten().or_else(|| {
            self.open_file(db, revision, memory_budget(config))
                .ok()
                .flatten()
        })
    }

    pub fn begin(&self, db: &Connection) -> Result<Option<View>> {
        let revision = pin_snapshot(db)?;
        if !self.stopped.load(Relaxed)
            && let Some(revision) = revision
        {
            return Ok(self.existing_view(db, revision).unwrap_or(None));
        }
        Ok(None)
    }
}

pub(crate) struct Preheat(std::sync::Weak<Cache>);

impl Drop for Preheat {
    fn drop(&mut self) {
        if let Some(cache) = self.0.upgrade() {
            cache.stop();
        }
    }
}

pub(crate) fn preheat(config: Config) -> Option<Preheat> {
    let (path, db) = index::active_reader(&config).ok()?;
    let revision = index::search_revision(&db).ok()??;
    if file::has_recent_file(&path, revision, MAX_OVERLAY as i64) {
        return None;
    }
    let cache = Cache::new(path);
    cache.warm(config, |_, _, _| {});
    Some(Preheat(Arc::downgrade(&cache)))
}

pub(crate) fn prepare(config: &Config, path: PathBuf) -> Result<()> {
    let _cleanup = index::ReaderCleanup(config);
    Cache::new(path).load(config, |_, _, _| {})
}

fn pin_snapshot(db: &Connection) -> Result<Option<i64>> {
    db.execute_batch("BEGIN")?;
    index::search_revision(db)
}

fn memory_budget(config: &Config) -> usize {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetPerformanceInfo, PERFORMANCE_INFORMATION,
    };
    let mut info = PERFORMANCE_INFORMATION::default();
    let size = std::mem::size_of_val(&info) as u32;
    let cap = if config.mode == "low" { 128 } else { 768 } * 1024 * 1024;
    if unsafe { K32GetPerformanceInfo(&mut info, size) } == 0 {
        return cap.min(128 * 1024 * 1024);
    }
    cap.min(info.PhysicalAvailable.saturating_mul(info.PageSize) / 8)
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
struct Entry {
    id: i64,
    size: i64,
    modified: i64,
    created: i64,
    end: u32,
    original_end: u32,
    directory: u32,
    attributes: u32,
    flags: u32,
    in_dev_folder: u32,
}

impl Entry {
    fn flag(&self, bit: u32) -> bool {
        self.flags & bit != 0
    }

    fn extension(&self) -> u32 {
        self.flags >> EXTENSION_SHIFT
    }

    fn set_extension(&mut self, id: u32) {
        self.flags = (self.flags & ((1 << EXTENSION_SHIFT) - 1)) | (id << EXTENSION_SHIFT);
    }
}

const ALT_NAME: u32 = 1;
const HAS_SIZE: u32 = 2;
const HAS_DATE: u32 = 4;
const HAS_CREATED: u32 = 8;
const EXTENSION_SHIFT: u32 = 4;

enum Extensions {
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

    fn id(&self, ext: &str) -> Option<u32> {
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

    fn name(&self, id: u32) -> Option<&str> {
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

// Positions are local to this immutable base. The overlay is always scanned
// separately, and a revision change invalidates the shadowed positions.
struct Candidates {
    key: LiteralQuery,
    positions: Vec<u32>,
}

struct LiteralQuery {
    revision: i64,
    case: bool,
    exclude_dev: bool,
    exclude_hidden: bool,
    types: FileTypes,
    terms: Vec<String>,
}

impl LiteralQuery {
    fn new(revision: i64, query: &Query, opt: &Options) -> Option<Self> {
        if !opt.incremental
            || opt.folder.is_some()
            || opt.allow_root.is_some()
            || opt.path
            || opt.word
            || opt.regex
        {
            return None;
        }
        let [group] = query.groups.as_slice() else {
            return None;
        };
        if group.is_empty() {
            return None;
        }
        let mut terms = Vec::with_capacity(group.len());
        for term in group {
            let Test::Text(Pattern::Literal(value)) = &term.test else {
                return None;
            };
            if term.invert || term.path || value.is_empty() {
                return None;
            }
            terms.push(value.clone());
        }
        Some(Self {
            revision,
            case: opt.case,
            exclude_dev: opt.exclude_dev,
            exclude_hidden: opt.exclude_hidden,
            types: query.types.clone(),
            terms,
        })
    }

    fn narrows(&self, old: &Self) -> bool {
        self.revision == old.revision
            && self.case == old.case
            && self.exclude_dev == old.exclude_dev
            && self.exclude_hidden == old.exclude_hidden
            && self.types == old.types
            && self.terms.len() >= old.terms.len()
            && self
                .terms
                .iter()
                .zip(&old.terms)
                .all(|(new, old)| new.starts_with(old))
    }
}

pub(crate) struct Names {
    entries: Data<Entry>,
    names: Data<u8>,
    directories: Data<Directory>,
    directory_entries: Data<u32>,
    prefixes: OnceLock<Option<Prefixes>>,
    original_prefixes: OnceLock<Vec<u8>>,
    original_names: Data<u8>,
    extensions: Extensions,
    stored_attributes: bool,
    path_order: OnceLock<Data<u32>>,
    path_order_checked: OnceLock<bool>,
    candidates: Mutex<Option<Candidates>>,
}

impl Names {
    fn collect_incremental(
        &self,
        key: LiteralQuery,
        filter: &Predicate<'_>,
        shadowed: &[usize],
        cancel: &AtomicBool,
    ) -> Result<Vec<u32>> {
        let previous = self.candidates.lock().unwrap().take();
        let found = if let Some(previous) = previous.filter(|old| key.narrows(&old.key)) {
            let mut path = MatchScratch::default();
            let mut found = Vec::new();
            for (n, i) in previous.positions.into_iter().enumerate() {
                if n % 4096 == 0 {
                    ensure!(!cancel.load(Relaxed), "Cancelled");
                }
                if filter.matches(self, i as usize, &mut path) {
                    found.push(i);
                }
            }
            found
        } else {
            filter.collect(self, shadowed, cancel)?
        };
        // Keep at most 1 MiB of positions. Dense matches favor a sequential scan.
        if found.len() <= (self.entries.len() / 8).min(1 << 18) && !cancel.load(Relaxed) {
            *self.candidates.lock().unwrap() = Some(Candidates {
                key,
                positions: found.clone(),
            });
        }
        Ok(found)
    }

    fn load(db: &Connection, count: usize, cancel: &AtomicBool, budget: usize) -> Result<Self> {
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

        cache.directory_entries.vec().resize(cache.directories.len(), 0);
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
                cache.directory_entries.vec()[slot as usize] =
                    u32::try_from(cache.entries.len())?;
            }
            let parent: i64 = row.get(1)?;
            let directory = *slots
                .get(&parent)
                .ok_or_else(|| anyhow::anyhow!("Missing parent"))?;
            cache.push_row(row, directory, name_budget)?;
        }
        Ok(cache)
    }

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

    fn load_changes(
        db: &Connection,
        ids: &[i64],
        previous: Option<&Overlay>,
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
                if let Some(i) = old.names.position(id) {
                    names.copy_entry(&old.names, i, &mut old_directories)?;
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

    fn push_directory(&mut self, path: &str) -> Result<u32> {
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

    fn position(&self, id: i64) -> Option<usize> {
        self.entries
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
    }

    fn prepare_path_order(&self, cancel: &AtomicBool) {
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

    fn path_order(&self) -> Option<&[u32]> {
        let order = self.path_order.get()?;
        // Filename queries need neither the sorted path indices nor their pages.
        self.path_order_checked
            .get_or_init(|| order.iter().all(|&i| (i as usize) < self.entries.len()))
            .then_some(&order[..])
    }

    fn prepare_prefixes(&self) -> bool {
        // A mapped cache stores each directory's filename and parent through its
        // entry. Expand the shared paths once when a search needs path text.
        self.prefixes
            .get_or_init(|| self.expand_prefixes())
            .is_some()
    }

    fn prepare_query_paths(&self, query: &Query, options: &Options) -> bool {
        for term in query.groups.iter().flatten() {
            match &term.test {
                Test::Drive(drive) if ascii_drive(drive).is_none() => {
                    if !self.prepare_prefixes() {
                        return false;
                    }
                }
                Test::Text(pattern) if term.path => {
                    if !self.prepare_prefixes() {
                        return false;
                    }
                    if options.case || matches!(pattern, Pattern::Regex { .. }) {
                        self.original_prefixes
                            .get_or_init(|| self.expand_original_prefixes());
                    }
                }
                _ => {}
            }
        }
        true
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
            if ascii != parent_ascii.len() + name.len() + 1 || (original != 0 && original != ascii) {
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

    fn prefixes(&self) -> &Prefixes {
        self.prefixes.get().and_then(Option::as_ref).unwrap()
    }

    fn prefix_range(&self, slot: usize, end: impl Fn(&Directory) -> u32) -> std::ops::Range<usize> {
        let start = slot.checked_sub(1).map_or(0, |i| end(&self.directories[i]));
        start as usize..end(&self.directories[slot]) as usize
    }

    fn prefix(&self, slot: u32) -> &[u8] {
        &self.prefixes().ascii[self.prefix_range(slot as usize, |d| d.end)]
    }

    fn original_prefix(&self, slot: u32) -> &[u8] {
        let range = self.prefix_range(slot as usize, |d| d.original_end);
        if range.is_empty() {
            self.prefix(slot)
        } else {
            &self.original_prefixes.get().unwrap()[range]
        }
    }

    fn folded_prefix(&self, slot: u32) -> &[u8] {
        let range = self.prefix_range(slot as usize, |d| d.folded_end);
        if range.is_empty() {
            self.prefix(slot)
        } else {
            &self.prefixes().folded[range]
        }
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

    pub fn query(query: &str, options: &Options) -> Option<Query> {
        if options.content.is_some()
            || !matches!(
                options.sort.as_str(),
                "" | "name" | "path" | "size" | "date" | "relevance"
            )
        {
            return None;
        }
        let clauses = search::clauses(query, options).ok()??;
        let relevance = (options.sort == "relevance").then(|| {
            search::NameRelevance::new(
                clauses
                    .iter()
                    .flatten()
                    .map(|(term, not)| (term.as_str(), *not)),
                options,
            )
        });
        let one_group = clauses.len() == 1;
        let mut types = FileTypes::from_filters(&options.files).ok()?;
        let mut groups = Vec::new();
        let mut narrow: Option<String> = None;
        for group in clauses {
            let mut prepared = Vec::new();
            for (value, invert) in group {
                let mut term = Term::compile(&value, invert, options).ok()?;
                if one_group && !invert {
                    if let Some(directory) = term.directory.take() {
                        if directory {
                            types.files = false;
                            types.extensions.clear();
                        } else {
                            types.folders = false;
                        }
                    }
                    if let Some(extensions) = term.extensions.take() {
                        types.restrict_extensions(extensions);
                    }
                    if !term.path {
                        let candidate = match &term.test {
                            Test::Text(Pattern::Literal(text))
                                if text.len() >= 3 && (!options.case || text.is_ascii()) =>
                            {
                                // A case-sensitive ASCII substring also occurs in the
                                // folded name. Verify matches against the original.
                                Some(if options.case {
                                    text.to_ascii_lowercase()
                                } else {
                                    text.clone()
                                })
                            }
                            Test::Text(Pattern::Regex { edge, interior, .. }) => {
                                edge.as_ref().or(interior.as_ref()).cloned()
                            }
                            _ => None,
                        };
                        if let Some(candidate) = candidate
                            && narrow
                                .as_ref()
                                .is_none_or(|current| candidate.len() > current.len())
                        {
                            narrow = Some(candidate);
                        }
                    }
                    if matches!(term.test, Test::Any) {
                        continue;
                    }
                }
                prepared.push(term);
            }
            groups.push(prepared);
        }
        let date_anchor = groups
            .iter()
            .flatten()
            .any(|term| matches!(&term.test, Test::Date { dates, .. } if dates.relative))
            .then(|| chrono::Local::now().date_naive());
        Some(Query {
            groups,
            narrow,
            types,
            relevance,
            date_anchor,
        })
    }

    fn name(&self, i: usize) -> &[u8] {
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

    fn original_name(&self, i: usize) -> &[u8] {
        let original = self.original_override(i);
        if original.is_empty() {
            self.name(i)
        } else {
            original
        }
    }

    fn compare_path(&self, a: usize, other: &Self, b: usize) -> Ordering {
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

fn dev_path(path: &str) -> bool {
    path.split(['\\', '/'])
        .any(|part| DEVELOPMENT_FOLDERS.contains(&part))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::FileFilter;
    use std::ffi::OsStr;

    fn date_fixture() -> (i64, i64) {
        let test = search::values::dates("2025-06-10").unwrap();
        let search::values::Interval::Range { first, last, .. } = test.ranges[0] else {
            unreachable!()
        };
        (first, last + 1)
    }

    fn add(db: &Connection, parent: i64, name: &str, attr: u32) -> i64 {
        index::put(db, parent, OsStr::new(name), attr, None, None, None).unwrap()
    }

    #[test]
    fn option_and_metadata_searches_match_sql() {
        let db = Connection::open_in_memory().unwrap();
        index::schema(&db).unwrap();
        let root = add(&db, 0, r"C:\Workspace\", 16);
        let mixed = add(&db, root, "MiXeD", 16);
        let greek = add(&db, mixed, "ΟΣ", 16);
        let (start, end) = date_fixture();
        index::put(
            &db,
            mixed,
            OsStr::new("Report.TXT"),
            0,
            Some(2048),
            Some(end),
            Some(start),
        )
        .unwrap();
        index::put(
            &db,
            mixed,
            OsStr::new("report-final.txt"),
            2,
            Some(512),
            Some(start),
            Some(end),
        )
        .unwrap();
        index::put(
            &db,
            greek,
            OsStr::new("ΟΣA.σ"),
            4,
            Some(99),
            Some(start - 1),
            Some(start - 1),
        )
        .unwrap();
        add(&db, greek, "NoExtension", 0);
        add(&db, root, "İSTANBUL.pdf", 0);
        add(&db, root, "LongſExample.txt", 0);
        index::finish(&db, true).unwrap();
        let count = db
            .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
            .unwrap();
        let names = Names::load(&db, count, &Default::default(), 32 * 1024 * 1024).unwrap();
        names.prepare_path_order(&Default::default());
        let view = View {
            base: Arc::new(names),
            overlay: None,
            revision: 0,
        };
        let cases = [
            (
                "Report",
                Options {
                    case: true,
                    ..Default::default()
                },
            ),
            (
                "REPORT",
                Options {
                    case: true,
                    ..Default::default()
                },
            ),
            (
                "Report",
                Options {
                    word: true,
                    ..Default::default()
                },
            ),
            (
                "Report",
                Options {
                    word: true,
                    case: true,
                    ..Default::default()
                },
            ),
            (
                "*.TXT",
                Options {
                    case: true,
                    ..Default::default()
                },
            ),
            (
                r"^(report|longs).*\.txt$",
                Options {
                    regex: true,
                    ..Default::default()
                },
            ),
            (
                r"^C:\\Workspace\\MiXeD\\Report\.TXT$",
                Options {
                    regex: true,
                    case: true,
                    path: true,
                    ..Default::default()
                },
            ),
            (
                r"MiXeD\Report",
                Options {
                    path: true,
                    case: true,
                    ..Default::default()
                },
            ),
            (
                r"mixed\report",
                Options {
                    path: true,
                    ..Default::default()
                },
            ),
            (
                r"ος\οσa",
                Options {
                    path: true,
                    ..Default::default()
                },
            ),
            (
                "file:Report path:MiXeD",
                Options {
                    path: true,
                    case: true,
                    ..Default::default()
                },
            ),
            (
                "dc:2025-06-10 dm:>=2025-06-10",
                Options {
                    files: vec![FileFilter::Text],
                    ..Default::default()
                },
            ),
            ("dm:2025-06-10 | dc:>2025-06-10", Options::default()),
            ("dm:<=2025-06-10", Options::default()),
            ("dc:<2025-06-10 OR system:yes", Options::default()),
            ("NOT dc:2025-06-10", Options::default()),
            ("drive:C size:>=1kb hidden:no", Options::default()),
            ("NOT size:>1", Options::default()),
            ("NOT ext:pdf OR folder:MiXeD", Options::default()),
            ("NOT *.txt", Options::default()),
            (
                "ext:pdf OR hidden:yes",
                Options {
                    files: vec![FileFilter::Text, FileFilter::Pdf],
                    ..Default::default()
                },
            ),
        ];
        for (query, options) in cases {
            for (sort, desc) in [("name", false), ("path", false), ("path", true)] {
                let options = Options {
                    sort: sort.into(),
                    desc,
                    ..options.clone()
                };
                let parsed = Names::query(query, &options).unwrap();
                let mut cached = Vec::new();
                view.stream(&db, &parsed, &options, &Default::default(), 48, None, |id| {
                    cached.push(id);
                    Ok(())
                })
                .unwrap();
                let plan = search::plan(&db, query, &options, None).unwrap();
                let mut sqlite = Vec::new();
                search::stream(&db, &plan, Default::default(), |id| {
                    sqlite.push(id);
                    Ok(())
                })
                .unwrap();
                assert_eq!(cached, sqlite, "{query:?} sorted by {sort}, desc={desc}");
            }
        }
        let opts = Options {
            regex: true,
            ..Default::default()
        };
        assert!(
            Names::query(r"^report.*\.txt$", &opts)
                .unwrap()
                .narrow
                .is_some()
        );
        assert!(Names::query(r"report|.*", &opts).unwrap().narrow.is_none());
        let regex = search::text_pattern(r"(?i).*bd[0-9]+\.txt$", &opts).unwrap().unwrap();
        assert_eq!(regex_prefilters(&regex, false), (Some(".txt".into()), Some("bd".into())));
    }

    #[test]
    fn cached_search_matches_sql_filters_and_order() {
        let db = Connection::open_in_memory().unwrap();
        index::schema(&db).unwrap();
        index::finish(&db, true).unwrap();
        let root = add(&db, 0, r"C:\", 16);
        let nested = add(&db, root, "DOC", 16);
        let dev = add(&db, nested, "node_modules", 16);
        let dev_child = add(&db, dev, "lib", 16);
        let nested_root = add(&db, 0, r"C:\DOC", 16);
        add(&db, root, "doc-old.txt", 0);
        let a = add(&db, nested, "Report A.txt", 0);
        let b = add(&db, nested_root, "report a.TXT", 0);
        db.execute("UPDATE files SET size=10,mtime=20 WHERE id=?", [a])
            .unwrap();
        db.execute("UPDATE files SET size=0,mtime=-1 WHERE id=?", [b])
            .unwrap();
        add(&db, dev_child, "report a.txt", 0);
        add(&db, nested, "숨김_report.txt", 2);
        add(&db, root, "Équipe-report.txt", 0);
        add(&db, root, "Êquipe-report.txt", 0);
        add(&db, root, "équipe-report.txt", 0);
        add(&db, root, "report.PDF", 0);
        add(&db, root, "report.DOCX", 0);
        add(&db, root, "report.Σ", 0);
        add(&db, root, "report.pdf.backup", 0);
        add(&db, root, "report.pdf", 16);
        add(&db, root, ".pdf", 0);
        let count = db
            .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
            .unwrap();
        let names = Names::load(&db, count, &Default::default(), 32 * 1024 * 1024).unwrap();
        names.prepare_path_order(&Default::default());
        let cache = View {
            base: Arc::new(names),
            overlay: None,
            revision: 0,
        };
        for query in [
            "",
            "report",
            "REPORT txt",
            "\"report a\"",
            "équipe",
            "숨김",
            "missing",
            "ext:.pdf;txt",
            "report AND ext:docx;pdf ext:pdf",
        ] {
            for (sort, desc) in [
                ("name", false),
                ("name", true),
                ("path", false),
                ("path", true),
                ("size", false),
                ("size", true),
                ("date", false),
                ("date", true),
            ] {
                for opt in [
                    Options::default(),
                    Options {
                        files: vec![FileFilter::Files],
                        exclude_dev: true,
                        exclude_hidden: true,
                        ..Default::default()
                    },
                    Options {
                        files: vec![FileFilter::Text, FileFilter::Office],
                        exclude_dev: true,
                        exclude_hidden: true,
                        ..Default::default()
                    },
                    Options {
                        files: vec![FileFilter::Folders, FileFilter::Pdf],
                        ..Default::default()
                    },
                    Options {
                        files: vec![FileFilter::Files, FileFilter::Pdf],
                        ..Default::default()
                    },
                    Options {
                        files: vec![FileFilter::Custom("*.PDF; .σ; backup".into())],
                        ..Default::default()
                    },
                    Options {
                        files: vec![FileFilter::Pdf, FileFilter::Custom(" ".into())],
                        ..Default::default()
                    },
                ] {
                    let opt = Options {
                        sort: sort.into(),
                        desc,
                        ..opt
                    };
                    let plan = search::plan(&db, query, &opt, None).unwrap();
                    let mut sql = Vec::new();
                    search::stream(&db, &plan, Default::default(), |id| {
                        sql.push(id);
                        Ok(())
                    })
                    .unwrap();
                    let parsed = Names::query(query, &opt).unwrap();
                    let mut actual = Vec::new();
                    assert!(
                        cache
                            .stream(&db, &parsed, &opt, &Default::default(), 2, None, |id| {
                                actual.push(id);
                                Ok(())
                            })
                            .unwrap()
                    );
                    assert_eq!(actual, sql, "{query:?} sorted by {sort}, desc={desc}");
                }
            }
        }
        let invalid = Options {
            files: vec![FileFilter::Custom("*".into())],
            ..Default::default()
        };
        assert!(Names::query("report", &invalid).is_none());
        assert!(search::plan(&db, "report", &invalid, None).is_err());
    }

    #[test]
    fn saved_directory_paths_share_parent_entries() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        let db = Connection::open(&path).unwrap();
        index::schema(&db).unwrap();
        index::finish(&db, false).unwrap();
        let root = add(&db, 0, r"C:\", 16);
        let upper = add(&db, root, "İstanbul", 16);
        let plain = add(&db, upper, "archive", 16);
        let nested = add(&db, plain, "ΣΟΣ", 16);
        let left = add(&db, nested, "README.txt", 0);
        let right = add(&db, upper, "README.txt", 0);

        let cancel = AtomicBool::default();
        let budget = 1024 * 1024;
        let original = Names::load(&db, 6, &cancel, budget).unwrap();
        original.prepare_path_order(&cancel);
        file::save(&path, 0, &original, &cancel).unwrap();
        let (_, mapped) = file::latest(&path, 0, budget).unwrap();
        assert!(mapped.prefixes.get().is_none());
        assert_eq!(mapped.directory_entries.len(), 5);
        let view = View {
            base: Arc::new(mapped),
            overlay: None,
            revision: 0,
        };
        let find = |query, sort, case| {
            let options = Options {
                sort,
                case,
                ..Default::default()
            };
            let query = Names::query(query, &options).unwrap();
            let mut hits = Vec::new();
            assert!(view
                .stream(&db, &query, &options, &cancel, 48, None, |id| {
                    hits.push(id);
                    Ok(())
                })
                .unwrap());
            hits
        };
        assert_eq!(find("README", "path".into(), false), [left, right]);
        let mapped = &view.base;
        assert!(mapped.prefixes.get().is_none());
        assert_eq!(find(r"path:archive\ΣΟΣ\README", "name".into(), true), [left]);
        for id in [left, right] {
            let slot = mapped.entries[mapped.position(id).unwrap()].directory;
            assert_eq!(mapped.prefix(slot), original.prefix(slot));
            assert_eq!(mapped.original_prefix(slot), original.original_prefix(slot));
            assert_eq!(mapped.folded_prefix(slot), original.folded_prefix(slot));
        }
    }

    #[test]
    fn cached_folder_scope_tracks_nested_roots_and_live_moves() {
        let db = Connection::open_in_memory().unwrap();
        index::schema(&db).unwrap();
        let root = add(&db, 0, r"C:\Project", 16);
        let work = add(&db, root, "Work", 16);
        let dev = add(&db, work, "NODE_MODULES", 16);
        let dev_file = add(&db, dev, "dev.txt", 0);
        let moved = add(&db, work, "moved.txt", 0);
        let nested_root = add(&db, 0, r"C:\Project\Work\External", 16);
        let kept = add(&db, nested_root, "kept.txt", 0);
        add(&db, root, "outside.txt", 0);
        index::finish(&db, false).unwrap();
        index::enable_search_changes(&db).unwrap();
        let names = Names::load(&db, 8, &Default::default(), 1024 * 1024).unwrap();
        names.prepare_path_order(&Default::default());
        let base = Base { names: Arc::new(names), revision: 0 };
        let mut options = Options {
            folder: Some(r"c:\project\work".into()),
            exclude_dev: true,
            sort: "path".into(),
            ..Default::default()
        };
        let find = |revision, options: &Options| {
            let view = View::with_changes(&base, &db, revision, None).unwrap().unwrap();
            let query = Names::query("", options).unwrap();
            let mut hits = Vec::new();
            assert!(view.stream(&db, &query, options, &Default::default(), 48, None, |id| {
                hits.push(id);
                Ok(())
            }).unwrap());
            let plan = search::plan(&db, "", options, None).unwrap();
            let mut expected = Vec::new();
            search::stream(&db, &plan, Default::default(), |id| {
                expected.push(id);
                Ok(())
            }).unwrap();
            assert_eq!(hits, expected);
            hits
        };
        assert_eq!(find(0, &options), [nested_root, kept, moved]);

        index::relocate(&db, moved, root, OsStr::new("moved.txt")).unwrap();
        index::relocate(&db, dev, work, OsStr::new("Packages")).unwrap();
        let revision = index::search_revision(&db).unwrap().unwrap();
        assert_eq!(find(revision, &options), [nested_root, kept, dev, dev_file]);
        options.folder = Some(r"C:\Project\Missing".into());
        assert!(find(revision, &options).is_empty());
    }

    #[test]
    fn failed_load_reports_once_then_retries_the_same_revision() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let db = Connection::open(&path).unwrap();
        index::schema(&db).unwrap();
        index::finish(&db, false).unwrap();
        add(&db, 0, r"C:\", 16);
        index::enable_search_changes(&db).unwrap();
        let cache = Cache::new(path);
        let config = Config::default();
        let mut reports = 0;
        let error = cache
            .load_with_budget(&config, 0, |_, count, _| {
                assert_eq!(count, 1);
                reports += 1;
            })
            .unwrap_err();
        assert!(error.is::<MemoryBudget>());
        assert_eq!(reports, 1);
        cache
            .load(&config, |_, _, _| panic!("duplicate report"))
            .unwrap();
        assert_eq!(cache.publication(), 0);
        cache.state.lock().unwrap().retry_at = Some(Instant::now());
        assert!(cache.retry_due());
        cache
            .load(&config, |_, _, _| panic!("duplicate report"))
            .unwrap();
        assert_eq!(cache.publication(), 1);
        assert!(!cache.retry_due());
    }

    #[test]
    fn persisted_base_is_reused_and_transactions_overlay_only_changed_entries() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.db");
        let writer = Connection::open(&path).unwrap();
        index::schema(&writer).unwrap();
        index::finish(&writer, false).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        let root = add(&writer, 0, r"C:\", 16);
        let folder = add(&writer, root, "old-folder", 16);
        let kept = add(&writer, folder, "keep.txt", 0);
        let removed = add(&writer, root, "removed.txt", 0);
        index::enable_search_changes(&writer).unwrap();
        let config = Config::default();
        let legacy = path.with_extension("db.search-0");
        std::fs::write(&legacy, b"old search format").unwrap();
        let cache = Cache::new(path.clone());
        cache
            .load(&config, |_, count, _| assert_eq!(count, 4))
            .unwrap();
        assert_eq!(cache.publication(), 1);
        assert!(!legacy.exists());
        let old = index::reader_at(&config, &path).unwrap();
        let old_names = cache.begin(&old).unwrap().unwrap();
        index::relocate(&writer, folder, root, OsStr::new("new-folder")).unwrap();
        index::relocate(&writer, kept, folder, OsStr::new("keep.pdf")).unwrap();
        let added = add(&writer, root, "new-file.txt", 0);
        index::remove(&writer, removed).unwrap();
        let fresh = index::reader_at(&config, &path).unwrap();
        let new_names = cache.begin(&fresh).unwrap().unwrap();
        assert!(Arc::ptr_eq(&old_names.base, &new_names.base));
        assert_eq!(new_names.count(), 4);
        assert!(new_names.find(removed).is_none());
        assert!(new_names.find(added).is_some());
        let (names, kept_position) = new_names.find(kept).unwrap();
        assert_eq!(
            names.prefix(names.entries[kept_position].directory),
            br"c:\new-folder\"
        );
        cache
            .load(&config, |_, count, _| assert_eq!(count, 4))
            .unwrap();
        assert_eq!(cache.publication(), 1);
        let reopened = Cache::new(path.clone());
        reopened
            .load(&config, |_, count, _| assert_eq!(count, 4))
            .unwrap();
        let reader = index::reader_at(&config, &path).unwrap();
        let mapped = reopened.begin(&reader).unwrap().unwrap();
        assert!(matches!(mapped.base.entries, Data::Mapped(..)));
        if let Extensions::Mapped { data, .. } = &mapped.base.extensions {
            let extension = mapped
                .base
                .extensions
                .name(mapped.base.extensions.id("txt").unwrap())
                .unwrap();
            let base = data.as_ptr() as usize;
            assert!((base..base + data.len()).contains(&(extension.as_ptr() as usize)));
        } else {
            panic!("Reopened cache copied the extension text");
        }
        assert_eq!(mapped.count(), 4);
        assert!(mapped.find(removed).is_none());
        assert!(mapped.find(added).is_some());
        for (filter, expected) in [(FileFilter::Text, vec![]), (FileFilter::Pdf, vec![kept])] {
            let options = Options {
                files: vec![filter],
                ..Default::default()
            };
            let parsed = Names::query("keep", &options).unwrap();
            let mut hits = Vec::new();
            mapped
                .stream(&reader, &parsed, &options, &Default::default(), 48, None, |id| {
                    hits.push(id);
                    Ok(())
                })
                .unwrap();
            assert_eq!(hits, expected);
        }
        for (term, options, affects) in [
            ("unrelated", Options::default(), false),
            ("removed", Options::default(), true),
            ("new-file", Options::default(), true),
            (
                "new-file",
                Options {
                    files: vec![FileFilter::Pdf],
                    ..Default::default()
                },
                false,
            ),
            (
                "new-file",
                Options {
                    files: vec![FileFilter::Text],
                    ..Default::default()
                },
                true,
            ),
        ] {
            let query = Names::query(term, &options).unwrap();
            assert_eq!(
                mapped
                    .affects_results(&old_names, &reader, &query, &options)
                    .unwrap(),
                affects
            );
        }

        let date = date_fixture().0;
        let previous_revision = mapped.revision;
        writer
            .execute("UPDATE files SET created_delta=? WHERE id=?", (date, kept))
            .unwrap();
        let fresh = index::reader_at(&config, &path).unwrap();
        let view = reopened.begin(&fresh).unwrap().unwrap();
        assert_eq!(view.revision, previous_revision + 1);
        let options = Options::default();
        let parsed = Names::query("dc:2025-06-10", &options).unwrap();
        assert!(
            view.affects_results(&mapped, &fresh, &parsed, &options)
                .unwrap()
        );
        let mut hits = Vec::new();
        view.stream(&fresh, &parsed, &options, &Default::default(), 48, None, |id| {
            hits.push(id);
            Ok(())
        })
        .unwrap();
        assert_eq!(hits, [kept]);
    }

    #[test]
    fn incremental_candidates_require_a_proven_subset() {
        let opt = Options {
            incremental: true,
            ..Default::default()
        };
        let key =
            |text: &str, rev, opt: &Options| LiteralQuery::new(rev, &Names::query(text, opt)?, opt);
        let old = key("rep", 1, &opt).unwrap();
        assert!(key("report 2026", 1, &opt).unwrap().narrows(&old));
        for text in [
            "re",
            "repo|other",
            "rep !draft",
            "rep*.txt",
            "path:rep",
            "ext:txt rep",
        ] {
            assert!(
                !key(text, 1, &opt).is_some_and(|q| q.narrows(&old)),
                "{text}"
            );
        }
        assert!(!key("report", 2, &opt).unwrap().narrows(&old));
        for other in [
            Options {
                exclude_hidden: true,
                ..opt.clone()
            },
            Options {
                case: true,
                ..opt.clone()
            },
            Options {
                regex: true,
                ..opt.clone()
            },
            Options {
                folder: Some(r"C:\".into()),
                ..opt.clone()
            },
        ] {
            assert!(!key("report", 1, &other).is_some_and(|q| q.narrows(&old)));
        }
    }

    #[test]
    fn selective_and_broad_searches_match_exact_sorted_results() {
        let mut db = Connection::open_in_memory().unwrap();
        index::schema(&db).unwrap();
        let tx = db.transaction().unwrap();
        let parent = add(&tx, 0, r"C:\", 16);
        for i in (0..20_000).rev() {
            add(&tx, parent, &format!("report-{i:05}.txt"), 0);
        }
        add(&tx, parent, "ab", 0);
        add(&tx, parent, "aba", 0);
        add(&tx, parent, "ababa", 0);
        // The contiguous name buffer must never join initials from two files.
        add(&tx, parent, "endㅎ", 0);
        add(&tx, parent, "ㄱstart", 0);
        add(&tx, parent, "한글.txt", 0);
        add(&tx, parent, "한글", 0);
        add(&tx, parent, "ᆯstart", 0);
        index::finish(&tx, false).unwrap();
        index::enable_search_changes(&tx).unwrap();
        tx.commit().unwrap();
        let names = Names::load(&db, 20_009, &Default::default(), 32 * 1024 * 1024).unwrap();
        names.prepare_path_order(&Default::default());
        let base = Base {
            names: Arc::new(names),
            revision: 0,
        };
        add(&db, parent, "report-00000-NEW.txt", 0);
        let view = View::with_changes(&base, &db, 1, None).unwrap().unwrap();
        for (term, desc, limit) in [
            ("report-00", false, None),
            ("report-000", true, Some(48)),
            ("report-000 txt", false, None),
            ("report-0", true, None),
            ("ababa", false, None),
            ("ㅎㄱ", false, None),
            ("initial:ㅎㄱ", true, Some(48)),
            ("report", false, Some(48)),
            ("report", true, Some(48)),
            ("report", false, Some(0)),
            ("", false, Some(48)),
            ("ext:txt", true, Some(48)),
        ] {
            let options = Options {
                sort: "path".into(),
                incremental: true,
                desc,
                ..Default::default()
            };
            let plan = search::plan(&db, term, &options, limit).unwrap();
            let mut sql = Vec::new();
            search::stream(&db, &plan, Default::default(), |id| {
                sql.push(id);
                Ok(())
            })
            .unwrap();
            let mut cached = Vec::new();
            let query = Names::query(term, &options).unwrap();
            view.stream(&db, &query, &options, &Default::default(), 48, limit, |id| {
                cached.push(id);
                Ok(())
            })
            .unwrap();
            assert_eq!(cached, sql, "{term} desc={desc} limit={limit:?}");
        }
    }
}
