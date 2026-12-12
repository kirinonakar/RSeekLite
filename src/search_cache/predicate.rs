//! Evaluate compiled filters against entries and scan the packed filename bytes.
use super::{
    Names, Query,
    names::{Entry, Extensions, HAS_CREATED, HAS_DATE, HAS_SIZE},
    query::{Pattern, Term, Test, ascii_drive},
};
use crate::search::{self, FileTypes, Options};
use anyhow::{Result, ensure};
use memchr::memmem::Finder;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

pub(super) struct Predicate<'a> {
    options: &'a Options,
    pub(super) types: &'a FileTypes,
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
    pub(super) fn new(query: &'a Query, options: &'a Options) -> Self {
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
                                let required = interior
                                    .as_ref()
                                    .or(edge.as_ref())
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

    pub(super) fn matches(&self, names: &Names, i: usize, scratch: &mut MatchScratch) -> bool {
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

    pub(super) fn has_prefilter(&self) -> bool {
        self.narrow.is_some() || self.initials.is_some()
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
                    Some(names.drive(entry.directory) == pair)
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
                if required
                    .as_ref()
                    .is_some_and(|finder| finder.find(names.name(i)).is_none())
                {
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

    pub(super) fn collect(
        &self,
        names: &Names,
        shadowed: &[usize],
        cancel: &AtomicBool,
    ) -> Result<Vec<u32>> {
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
                    .map(|i| {
                        finder
                            .find_iter(&names[i..(i + sample).min(names.len())])
                            .count()
                    })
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
pub(super) struct MatchScratch {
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

pub(super) struct SelectedTypes {
    files: bool,
    folders: bool,
    extensions: Vec<bool>,
}

impl SelectedTypes {
    pub(super) fn new(types: &FileTypes, dictionary: &Extensions) -> Self {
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

    pub(super) fn empty(&self) -> bool {
        !self.files && !self.folders && self.extensions.is_empty()
    }

    pub(super) fn matches(&self, entry: &Entry) -> bool {
        if entry.attributes & 16 != 0 {
            self.folders
        } else {
            self.files || self.extensions.get(entry.extension() as usize) == Some(&true)
        }
    }
}
