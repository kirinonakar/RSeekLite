use super::Cancellation;
use anyhow::Result;
use regex_automata::{
    MatchKind,
    nfa::thompson::{NFA, State, WhichCaptures},
    util::{prefilter::Prefilter, primitives::StateID, syntax},
};
use std::{mem, ops::Range};

pub(super) struct Pattern {
    nfa: NFA,
    prefix: Option<Prefilter>,
    pub max_len: Option<usize>,
}

impl Pattern {
    pub fn new(pattern: &str, sensitive: bool, size_limit: usize) -> Result<Self> {
        let hir = syntax::parse_with(
            pattern,
            &syntax::Config::new()
                .utf8(false)
                .case_insensitive(!sensitive),
        )?;
        let nfa = NFA::compiler()
            .configure(
                NFA::config()
                    .utf8(false)
                    .which_captures(WhichCaptures::None)
                    .nfa_size_limit(Some(size_limit)),
            )
            .build_from_hir(&hir)?;
        let prefix = if nfa.is_always_start_anchored() {
            None
        } else {
            Prefilter::from_hir_prefix(MatchKind::LeftmostFirst, &hir)
                .filter(|prefix| prefix.max_needle_len() < 64 << 10)
        };
        Ok(Self {
            nfa,
            prefix,
            max_len: hir.properties().maximum_len(),
        })
    }

    pub fn lookahead(&self) -> usize {
        // Keep a full UTF-8 scalar for Unicode word assertions at a buffer boundary.
        self.prefix
            .as_ref()
            .map_or(0, Prefilter::max_needle_len)
            .max(5)
    }

    pub fn may_match(&self, bytes: &[u8]) -> bool {
        self.prefix
            .as_ref()
            .is_none_or(|prefix| prefix.find(bytes, (0..bytes.len()).into()).is_some())
    }
}

pub(super) struct StreamMatch<'a> {
    pub pattern: &'a Pattern,
    active: Vec<(StateID, usize)>,
    next: Vec<(StateID, usize)>,
    pub found: Option<Range<usize>>,
    seen: Vec<usize>,
    step: usize,
}

impl<'a> StreamMatch<'a> {
    pub fn new(pattern: &'a Pattern) -> Self {
        Self {
            pattern,
            active: Vec::new(),
            next: Vec::new(),
            found: None,
            seen: Vec::new(),
            step: 0,
        }
    }

    pub fn reset(&mut self) {
        self.active.clear();
        self.next.clear();
        self.found = None;
        self.seen.resize(self.pattern.nfa.states().len(), 0);
    }

    // Visit paths in leftmost-first order. A match discards lower-priority
    // paths, but greedy repetitions already in 'next' may still extend it.
    pub fn advance(
        &mut self,
        bytes: &[u8],
        base: usize,
        positions: Range<usize>,
        cancel: &Cancellation<'_>,
    ) {
        let nfa = &self.pattern.nfa;
        let anchored = nfa.is_always_start_anchored();
        let start = nfa.start_anchored();
        let mut at = positions.start;
        let mut check_at = at;
        while at < positions.end {
            if at >= check_at {
                if cancel.check().is_err() {
                    return;
                }
                check_at = at + 4096;
            }
            if self.active.is_empty() {
                if self.found.is_some() || (anchored && base + at != 0) {
                    return;
                }
                if let Some(prefix) = &self.pattern.prefix {
                    let Some(hit) = prefix.find(bytes, (at..bytes.len()).into()) else {
                        return;
                    };
                    at = hit.start;
                    if at >= positions.end {
                        return;
                    }
                }
            }
            if self.found.is_none() && (!anchored || base + at == 0) {
                self.active.push((start, base + at));
            }
            self.active.reverse();
            self.step += 1;
            while let Some((id, from)) = self.active.pop() {
                let seen = &mut self.seen[id.as_usize()];
                if *seen == self.step {
                    continue;
                }
                *seen = self.step;
                match nfa.state(id) {
                    State::Match { .. } => {
                        self.found = Some(from..base + at);
                        self.active.clear();
                        break;
                    }
                    State::Fail => {}
                    State::Look { look, next } => {
                        if nfa.look_matcher().matches(*look, bytes, at) {
                            self.active.push((*next, from));
                        }
                    }
                    State::Capture { next, .. } => self.active.push((*next, from)),
                    State::Union { alternates } => self
                        .active
                        .extend(alternates.iter().rev().map(|&id| (id, from))),
                    State::BinaryUnion { alt1, alt2 } => {
                        self.active.extend([(*alt2, from), (*alt1, from)])
                    }
                    State::ByteRange { trans } => {
                        if trans.matches(bytes, at) {
                            self.next.push((trans.next, from));
                        }
                    }
                    State::Sparse(trans) => self
                        .next
                        .extend(trans.matches(bytes, at).map(|id| (id, from))),
                    State::Dense(trans) => self
                        .next
                        .extend(trans.matches(bytes, at).map(|id| (id, from))),
                }
            }
            mem::swap(&mut self.active, &mut self.next);
            at += 1;
        }
    }
}
