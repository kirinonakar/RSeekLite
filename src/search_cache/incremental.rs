//! Reuse candidate positions when a literal query narrows on the same revision.
use super::{
    Names, Query,
    predicate::{MatchScratch, Predicate},
    query::{Pattern, Test},
};
use crate::search::{FileTypes, Options};
use anyhow::{Result, ensure};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

// Positions are local to this immutable base. The overlay is always scanned
// separately, and a revision change invalidates the shadowed positions.
pub(super) struct Candidates {
    key: LiteralQuery,
    positions: Vec<u32>,
}

pub(super) struct LiteralQuery {
    revision: i64,
    case: bool,
    exclude_dev: bool,
    exclude_hidden: bool,
    types: FileTypes,
    terms: Vec<String>,
}

impl LiteralQuery {
    pub(super) fn new(revision: i64, query: &Query, opt: &Options) -> Option<Self> {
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

    pub(super) fn narrows(&self, old: &Self) -> bool {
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

impl Names {
    pub(super) fn collect_incremental(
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
}
