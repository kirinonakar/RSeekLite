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
        Ok(Self { nfa, prefix })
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
    active: Vec<StateID>,
    next: Vec<StateID>,
    seen: Vec<usize>,
    step: usize,
}

impl<'a> StreamMatch<'a> {
    pub fn new(pattern: &'a Pattern) -> Self {
        Self {
            pattern,
            active: Vec::new(),
            next: Vec::new(),
            seen: Vec::new(),
            step: 0,
        }
    }

    pub fn reset(&mut self) {
        self.active.clear();
        self.next.clear();
        self.seen.resize(self.pattern.nfa.states().len(), 0);
    }

    // Only existence matters, so paths reaching the same state at the same
    // byte can merge. Keep the active states and real look-around bytes across
    // buffers so even unbounded repetitions can span the entire line.
    pub fn matches(
        &mut self,
        bytes: &[u8],
        positions: Range<usize>,
        cancel: &Cancellation<'_>,
    ) -> bool {
        let nfa = &self.pattern.nfa;
        let anchored = nfa.is_always_start_anchored();
        let start = nfa.start_anchored();
        let mut at = positions.start;
        let mut check_at = at;
        while at < positions.end {
            if at >= check_at {
                if cancel.check().is_err() {
                    return false;
                }
                check_at = at + 4096;
            }
            if self.active.is_empty() {
                if anchored && at != 0 {
                    return false;
                }
                if let Some(prefix) = &self.pattern.prefix {
                    let Some(hit) = prefix.find(bytes, (at..bytes.len()).into()) else {
                        return false;
                    };
                    at = hit.start;
                    if at >= positions.end {
                        return false;
                    }
                }
            }
            if !anchored || at == 0 {
                self.active.push(start);
            }
            self.step += 1;
            while let Some(id) = self.active.pop() {
                let seen = &mut self.seen[id.as_usize()];
                if *seen == self.step {
                    continue;
                }
                *seen = self.step;
                match nfa.state(id) {
                    State::Match { .. } => return true,
                    State::Fail => {}
                    State::Look { look, next } => {
                        if nfa.look_matcher().matches(*look, bytes, at) {
                            self.active.push(*next);
                        }
                    }
                    State::Capture { next, .. } => self.active.push(*next),
                    State::Union { alternates } => self.active.extend_from_slice(alternates),
                    State::BinaryUnion { alt1, alt2 } => self.active.extend([*alt1, *alt2]),
                    State::ByteRange { trans } => {
                        if trans.matches(bytes, at) {
                            self.next.push(trans.next);
                        }
                    }
                    State::Sparse(trans) => self.next.extend(trans.matches(bytes, at)),
                    State::Dense(trans) => self.next.extend(trans.matches(bytes, at)),
                }
            }
            mem::swap(&mut self.active, &mut self.next);
            at += 1;
        }
        false
    }
}
