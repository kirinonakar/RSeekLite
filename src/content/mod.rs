mod access;
mod cache;
mod encoding;
mod office;
mod pdf;
mod stream_regex;
mod worker;
pub(crate) use access::{ReadPolicy, SearchRoot, absolute_path};
use anyhow::{Result, ensure};
use regex::bytes::{Regex, RegexBuilder};
use std::{
    collections::VecDeque,
    ops::Range,
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
pub const TEXT: &str = "txt md markdown log json jsonl toml yaml yml csv tsv xml html htm css ini cfg conf env rs py js jsx ts tsx c cpp h hpp cs java kt kts go rb php sh bat ps1 sql tex srt";
pub const OFFICE: &str = "doc docx docm ppt pptx pptm xls xlsx xlsm hwp hwpx odt ods odp rtf";
pub const DEFAULT_PRESET: &str = "all";
pub const BINARY: &str = concat!(
    "exe dll com sys ocx cpl scr msi msp bin obj lib pdb a o so dylib class pyc wasm dmp lnk ",
    "zip zipx 7z rar gz tgz bz2 tbz2 xz txz zst tzst lz4 lzma cab arj apk aab jar war deb rpm ",
    "png jpg jpeg jpe jfif gif bmp dib tif tiff webp heic heif avif ico icns psd dds raw dng ",
    "cr2 cr3 nef arw orf raf rw2 mp3 wav flac aac m4a ogg oga opus wma aiff aif mid midi ",
    "mp4 m4v mkv mov avi wmv webm mpeg mpg m2ts mts vob flv 3gp 3g2 ",
    "iso img vhd vhdx vmdk vdi wim esd swm sqlite sqlite3 mdb accdb dbf pst ost ",
    "ttf otf woff woff2 ttc eot fnt chm xps oxps"
);

fn has_extension(list: &str, ext: &str) -> bool {
    list.split_whitespace().any(|item| item == ext)
}

pub fn parse_extensions(list: &str) -> Result<Vec<String>> {
    let exts = list
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .filter(|s| !s.is_empty())
        .map(|x| {
            x.trim_start_matches("*.")
                .trim_start_matches('.')
                .to_lowercase()
        })
        .collect::<Vec<_>>();
    ensure!(
        !exts.is_empty()
            && exts.len() <= 256
            && exts
                .iter()
                .all(|s| !s.is_empty() && s.len() <= 64 && !s.contains(['*', '?', '/', '\\'])),
        "Enter extensions separated by semicolons"
    );
    Ok(exts)
}

#[derive(Clone, Default)]
pub struct Request {
    pub text: String,
    pub types: String,
    pub extensions: String,
    pub rg_case: Option<bool>,
}
impl Request {
    pub fn scope(&self) -> Result<Scope> {
        Ok(match self.types.as_str() {
            "" | "text" => Scope::Text,
            "office" => Scope::Office,
            "pdf" => Scope::Pdf,
            "all" => Scope::All,
            "custom" => Scope::Custom(parse_extensions(&self.extensions)?),
            _ => anyhow::bail!("Unknown file type preset"),
        })
    }

    pub(crate) fn filter(&self, case: bool, word: bool, cache_mib: u32) -> Result<Filter> {
        if let Some(case) = self.rg_case {
            Filter::rg(&self.text, case, word, cache_mib)
        } else {
            Filter::new(&self.text, case, word, cache_mib)
        }
    }
}
pub enum Scope {
    Text,
    Office,
    Pdf,
    All,
    Custom(Vec<String>),
}
impl Scope {
    pub(crate) fn accepts(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        !has_extension(BINARY, &ext)
            && match self {
                Self::Text => ext != "pdf" && !has_extension(OFFICE, &ext),
                Self::Office => has_extension(OFFICE, &ext),
                Self::Pdf => ext == "pdf",
                Self::All => true,
                Self::Custom(extensions) => extensions.contains(&ext),
            }
    }
}
#[derive(Debug)]
pub(crate) struct DocumentTimeout;

impl std::fmt::Display for DocumentTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Document parser timed out")
    }
}
impl std::error::Error for DocumentTimeout {}

#[derive(Clone, Copy)]
pub(crate) struct Cancellation<'a> {
    deadline: Option<Instant>,
    request: &'a AtomicBool,
    finished: &'a AtomicBool,
}

impl<'a> Cancellation<'a> {
    pub fn new(request: &'a AtomicBool, finished: &'a AtomicBool) -> Self {
        Self {
            request,
            finished,
            deadline: None,
        }
    }

    fn with_timeout(self, timeout: Duration) -> Self {
        Self {
            deadline: Some(Instant::now() + timeout),
            ..self
        }
    }

    pub fn check(&self) -> Result<()> {
        ensure!(
            !self.request.load(Ordering::Relaxed) && !self.finished.load(Ordering::Relaxed),
            "Cancelled"
        );
        if self.deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(DocumentTimeout.into());
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Filter {
    matcher: Regex,
    sensitive: bool,
    line_pattern: Arc<OnceLock<Result<stream_regex::Pattern, String>>>,
    context: usize,
    cache_mib: u32,
    access: ReadPolicy,
    /// Scan line by line so anchors follow line boundaries.
    line_based: bool,
}

pub(crate) struct Scanner {
    filter: Filter,
    cache: Option<Option<cache::Cache>>,
    read_buffers: encoding::Buffers,
}

impl Filter {
    const REGEX_SIZE_LIMIT: usize = 4 << 20;

    pub fn new(text: &str, sensitive: bool, word: bool, cache_mib: u32) -> Result<Self> {
        ensure!(
            !text.trim().is_empty() && text.len() <= 16384,
            "Enter content search text"
        );
        let pattern = regex::escape(text);
        let pattern = if word {
            format!(r"\b{pattern}\b")
        } else {
            pattern
        };
        Self::from_pattern(&pattern, sensitive, text.len() * 4 + 12, cache_mib)
    }
    pub(crate) fn rg(text: &str, sensitive: bool, word: bool, cache_mib: u32) -> Result<Self> {
        ensure!(text.len() <= 16384, "Content search pattern too long");
        let pattern = if word {
            format!(r"\b(?:{text})\b")
        } else {
            text.to_owned()
        };
        let mut filter = Self::from_pattern(&pattern, sensitive, 0, cache_mib)?;
        filter.line_based = true;
        Ok(filter)
    }
    pub(crate) fn from_pattern(
        pattern: &str,
        sensitive: bool,
        context: usize,
        cache_mib: u32,
    ) -> Result<Self> {
        Ok(Self {
            matcher: RegexBuilder::new(pattern)
                .case_insensitive(!sensitive)
                .size_limit(Self::REGEX_SIZE_LIMIT)
                .build()?,
            sensitive,
            line_pattern: Arc::default(),
            context,
            cache_mib,
            access: ReadPolicy::default(),
            line_based: false,
        })
    }

    fn line_pattern(&self) -> Result<&stream_regex::Pattern> {
        self.line_pattern
            .get_or_init(|| {
                stream_regex::Pattern::new(
                    self.matcher.as_str(),
                    self.sensitive,
                    Self::REGEX_SIZE_LIMIT,
                )
                .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))
    }

    /// Byte ranges of each match in a printed line, used to colorize rg output.
    pub(crate) fn match_ranges(&self, text: &str) -> Vec<std::ops::Range<usize>> {
        self.matcher
            .find_iter(text.as_bytes())
            .filter(|matched| matched.start() < matched.end())
            .map(|matched| matched.start()..matched.end())
            .collect()
    }

    pub(crate) fn with_access(mut self, access: ReadPolicy) -> Self {
        self.access = access;
        self
    }
    pub fn scanner(&self) -> Scanner {
        Scanner {
            filter: self.clone(),
            cache: None,
            read_buffers: encoding::Buffers::default(),
        }
    }

    /// Deliver completed lines without retaining a pipeline's entire output.
    pub(crate) fn stream_lines(
        &self,
        reader: impl std::io::Read,
        limits: LineLimits,
        mut emit: impl FnMut(&[MatchLine]) -> Result<()>,
    ) -> Result<usize> {
        let stop = AtomicBool::new(false);
        let cancel = Cancellation::new(&stop, &stop);
        let mut lines = Lines::new(self, &[], &cancel, limits, false)?;
        let mut output = Ok(());
        encoding::Buffers::default().scan_reader::<true>(
            reader,
            false,
            &cancel,
            |bytes, eof| {
                let first = lines.matches.count == 0;
                let done = lines.chunk(bytes, eof);
                // Notify count-only and quiet callers once for first-match timing.
                if !lines.matches.lines.is_empty() || (first && lines.matches.count > 0) {
                    output = emit(&lines.matches.lines);
                    lines.matches.lines.clear();
                }
                done || output.is_err()
            },
        )?;
        output?;
        lines.check_limit()?;
        Ok(lines.matches.count)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LineLimits {
    pub count: usize,
    pub line_bytes: usize,
    pub total_bytes: usize,
    pub before: usize,
    pub after: usize,
    pub invert: bool,
    pub only_matching: bool,
    pub count_only: bool,
}

impl LineLimits {
    pub const UNLIMITED: Self = Self {
        count: usize::MAX,
        line_bytes: usize::MAX,
        total_bytes: usize::MAX,
        before: 0,
        after: 0,
        invert: false,
        only_matching: false,
        count_only: false,
    };
    /// Stop at the first matching line and keep no line text.
    pub const FIRST_MATCH: Self = Self {
        count: 0,
        ..Self::UNLIMITED
    };
}

#[derive(serde::Serialize)]
pub(crate) struct MatchLocation {
    pub match_start: usize,
    pub match_end: usize,
    pub byte_offset: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub preview_start: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(serde::Serialize)]
pub(crate) struct MatchLine {
    pub line_number: usize,
    #[serde(flatten)]
    pub location: Option<MatchLocation>,
    #[serde(skip)]
    pub omitted_end: bool,
    /// PDF matches report the page that held the line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    pub text: String,
    #[serde(rename = "context", skip_serializing_if = "std::ops::Not::not")]
    pub is_context: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

impl MatchLine {
    pub fn omitted_start(&self) -> bool {
        self.truncated && self.location.as_ref().is_some_and(|m| m.preview_start != 0)
    }
}

#[derive(Default)]
pub(crate) struct LineMatches {
    pub lines: Vec<MatchLine>,
    pub truncated: bool,
    pub count: usize,
}

struct Lines<'a> {
    matches: LineMatches,
    limits: LineLimits,
    number: usize,
    page: usize,
    pages: bool,
    bytes: usize,
    cancel: &'a Cancellation<'a>,
    matcher: &'a Regex,
    alternatives: &'a [Filter],
    pending: Vec<u8>,
    after_cr: bool,
    long_line: Option<LongLine>,
    streams: Vec<stream_regex::StreamMatch<'a>>,
    lookahead: usize,
    offset: usize,
    line_offset: usize,
    over_limit: bool,
    before: VecDeque<ContextLine>,
    after: usize,
}

#[derive(Default)]
struct LongLine {
    base: usize,
    preview: Vec<u8>,
    preview_start: usize,
    found: Option<Range<usize>>,
    // End of the previous -o match, used for overlap and empty-match rules.
    last_end: Option<usize>,
}

#[derive(Default)]
struct ContextLine {
    number: usize,
    page: Option<usize>,
    text: Vec<u8>,
    truncated: bool,
}

const MAX_LINE_TEXT: usize = 256 << 10;
// One extra byte lets a preview trim an incomplete UTF-8 character.
const MAX_PENDING_LINE: usize = MAX_LINE_TEXT + 1;
const CONTEXT_BYTES: usize = crate::MATCH_CONTEXT * 4;
const MAX_WINDOW_MATCH: usize = 64 << 10;
const LOOKBEHIND: usize = MAX_WINDOW_MATCH + CONTEXT_BYTES;
const MAX_BUFFERED_LINE: usize = 16 << 20;

#[derive(Debug)]
pub(crate) struct LineTooLong;

impl std::fmt::Display for LineTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Line exceeds 16 MiB for --only-matching with a wide or unbounded regex")
    }
}
impl std::error::Error for LineTooLong {}

// The window may start or end inside a scalar. Count only leading bytes
// and prefer the match over surrounding context when the byte budget is tight.
fn excerpt_range(bytes: &[u8], found: Range<usize>, limit: usize) -> Range<usize> {
    let boundary = |i: usize| bytes.get(i).is_none_or(|b| b & 0xc0 != 0x80);
    let mut start = found.start;
    for _ in 0..crate::MATCH_CONTEXT {
        if start == 0 {
            break;
        }
        let mut prev = start - 1;
        while prev > 0 && !boundary(prev) {
            prev -= 1;
        }
        if !boundary(prev) || found.end - prev > limit {
            break;
        }
        start = prev;
    }
    let mut end = found.end.min(start + limit);
    for _ in 0..crate::MATCH_CONTEXT {
        if end == bytes.len() || end == start + limit {
            break;
        }
        end += 1;
        while end < bytes.len() && !boundary(end) {
            end += 1;
        }
        end = end.min(start + limit);
    }
    while end > start && !boundary(end) {
        end -= 1;
    }
    start..end
}

impl<'a> Lines<'a> {
    fn new(
        filter: &'a Filter,
        alternatives: &'a [Filter],
        cancel: &'a Cancellation<'a>,
        limits: LineLimits,
        pages: bool,
    ) -> Result<Self> {
        let streams = std::iter::once(filter)
            .chain(alternatives)
            .map(|filter| Ok(stream_regex::StreamMatch::new(filter.line_pattern()?)))
            .collect::<Result<Vec<_>>>()?;
        let lookahead = streams
            .iter()
            .map(|stream| stream.pattern.lookahead())
            .max()
            .unwrap_or(5);
        Ok(Self {
            matches: LineMatches::default(),
            limits,
            number: 0,
            page: 1,
            pages,
            bytes: 0,
            cancel,
            matcher: &filter.matcher,
            alternatives,
            pending: Vec::new(),
            after_cr: false,
            long_line: None,
            streams,
            lookahead,
            offset: 0,
            line_offset: 0,
            over_limit: false,
            before: VecDeque::new(),
            after: 0,
        })
    }

    fn reset(&mut self) {
        self.matches = LineMatches::default();
        self.number = 0;
        self.page = 1;
        self.bytes = 0;
        self.pending.clear();
        self.after_cr = false;
        self.long_line = None;
        self.offset = 0;
        self.line_offset = 0;
        self.over_limit = false;
        self.before.clear();
        self.after = 0;
    }

    fn chunk(&mut self, mut bytes: &[u8], eof: bool) -> bool {
        // A CR ends its line immediately. Skip the LF if a CRLF pair spans two chunks.
        if eof || !bytes.is_empty() {
            let after_cr = std::mem::replace(&mut self.after_cr, !eof && bytes.ends_with(b"\r"));
            if after_cr && let Some(rest) = bytes.strip_prefix(b"\n") {
                bytes = rest;
                self.offset += 1;
                self.line_offset += 1;
            }
        }
        self.offset += bytes.len();
        let base = self.offset - bytes.len();
        let mut breaks = memchr::memchr2_iter(b'\r', b'\n', bytes)
            .filter(|&i| i == 0 || bytes[i] != b'\n' || bytes[i - 1] != b'\r');
        let after_break = |i| {
            let next = i + 1;
            next + usize::from(bytes[i] == b'\r' && bytes.get(next) == Some(&b'\n'))
        };

        let start = if !self.pages
            && !self.limits.invert
            && self
                .streams
                .iter()
                .all(|stream| !stream.pattern.may_match(bytes))
        {
            // The first line can match across this chunk's boundary.
            let mut start = 0;
            while (self.after > 0 || !self.pending.is_empty() || self.long_line.is_some())
                && let Some(end) = breaks.next()
            {
                if self.line_part(&bytes[start..end], true) {
                    return true;
                }
                start = after_break(end);
                self.line_offset = base + start;
            }
            if let Some(last) = breaks.next_back() {
                // Keep only the last few complete lines of a match-free chunk.
                let mut end = last;
                let mut suffix = Vec::new();
                for _ in 0..self.limits.before {
                    if let Some(previous) = breaks.next_back() {
                        suffix.push(after_break(previous)..end);
                        end = previous;
                    } else {
                        suffix.push(start..end);
                        start = after_break(end);
                        break;
                    }
                }
                if start <= end {
                    self.number += 1 + breaks.count();
                }
                for range in suffix.into_iter().rev() {
                    self.number += 1;
                    self.remember(&bytes[range], false);
                }
                after_break(last)
            } else {
                start
            }
        } else {
            let mut start = 0;
            for end in breaks {
                if self.line_part(&bytes[start..end], true) {
                    return true;
                }
                start = after_break(end);
                self.line_offset = base + start;
            }
            start
        };
        if start != 0 {
            self.line_offset = base + start;
        }
        let bytes = &bytes[start..];
        if bytes.is_empty() && self.pending.is_empty() && self.long_line.is_none() {
            return false;
        }
        let stop = self.line_part(bytes, eof);
        if eof {
            self.line_offset = self.offset;
        }
        stop
    }

    fn check_limit(&self) -> Result<()> {
        if self.over_limit {
            return Err(LineTooLong.into());
        }
        Ok(())
    }

    fn line_part(&mut self, mut bytes: &[u8], end_of_line: bool) -> bool {
        if end_of_line && self.pending.is_empty() && bytes.len() <= MAX_PENDING_LINE {
            return self.visit(bytes);
        }
        let only = self.limits.only_matching && !self.limits.invert && self.limits.count != 0;
        // A bounded match can be decided once its maximum width plus a full
        // scalar for word/line assertions is available past the search cursor.
        let width = self.streams[0]
            .pattern
            .max_len
            .filter(|&n| n <= MAX_WINDOW_MATCH);
        let full_line = only && width.is_none();
        if full_line && bytes.len() > MAX_BUFFERED_LINE - self.pending.len() {
            self.over_limit = true;
            return true;
        }
        if full_line && end_of_line && self.pending.is_empty() {
            return self.visit(bytes);
        }
        let mut pending = std::mem::take(&mut self.pending);
        while !full_line && bytes.len() > MAX_PENDING_LINE - pending.len() {
            let room = MAX_PENDING_LINE - pending.len();
            pending.extend_from_slice(&bytes[..room]);
            bytes = &bytes[room..];
            if self.long_line.is_none() {
                self.number += 1;
                let mut line = LongLine::default();
                if self.limits.invert || self.limits.before > 0 || self.after > 0 {
                    line.preview.extend_from_slice(&pending);
                }
                self.long_line = Some(line);
                if !only {
                    for stream in &mut self.streams {
                        stream.reset();
                    }
                }
            }
            let (ahead, behind) = if only {
                (width.unwrap() + 4, 4)
            } else {
                (self.lookahead.max(CONTEXT_BYTES + 4), LOOKBEHIND)
            };
            let end = pending.len() - ahead;
            let mut line = self.long_line.take().unwrap();
            let start = if line.base == 0 { 0 } else { behind };
            if self.scan_window(&mut line, &pending, start..end, only)
                || self.cancel.check().is_err()
            {
                return true;
            }
            line.base += end - behind;
            pending.copy_within(end - behind.., 0);
            pending.truncate(ahead + behind);
            self.long_line = Some(line);
        }
        pending.extend_from_slice(bytes);
        let stop = if !end_of_line {
            false
        } else if let Some(mut line) = self.long_line.take() {
            // Test the last byte boundary as well so end anchors see the true line ending.
            let start = if only { 4 } else { LOOKBEHIND };
            self.scan_window(&mut line, &pending, start..pending.len() + 1, only)
                || (line.last_end.is_none()
                    && self.collect(
                        &line.preview,
                        line.preview_start,
                        line.base + pending.len(),
                        line.found,
                    ))
        } else {
            self.visit(&pending)
        };
        if end_of_line {
            pending.clear();
        }
        self.pending = pending;
        stop
    }

    fn scan_window(
        &mut self,
        line: &mut LongLine,
        bytes: &[u8],
        positions: Range<usize>,
        only: bool,
    ) -> bool {
        if only {
            let mut at = positions
                .start
                .max(line.last_end.unwrap_or(0).saturating_sub(line.base));
            while at < positions.end {
                let Some(m) = self.matcher.find_at(bytes, at) else {
                    break;
                };
                if m.start() >= positions.end {
                    break;
                }
                let range = line.base + m.start()..line.base + m.end();
                // find_iter suppresses an empty match immediately after a match.
                if !m.is_empty() || line.last_end != Some(range.end) {
                    if line.last_end.is_none() && self.begin_match() {
                        return true;
                    }
                    line.last_end = Some(range.end);
                    if self.only_match(m.as_bytes(), range) {
                        return true;
                    }
                }
                at = m.end() + usize::from(m.is_empty());
            }
            return false;
        }

        for stream in &mut self.streams {
            stream.advance(bytes, line.base, positions.clone(), self.cancel);
        }
        let Some(found) = self
            .streams
            .iter()
            .filter_map(|s| s.found.as_ref())
            .min_by_key(|m| m.start)
        else {
            return false;
        };
        if line.found.as_ref() == Some(found) {
            return false;
        }
        line.found = Some(found.clone());
        if self.limits.invert || self.limits.count_only || self.limits.count == 0 {
            return false;
        }
        // A match longer than the retained window can only show an excerpt.
        // Keep its beginning when available, otherwise show its ending.
        let end = found.end - line.base;
        let start = found.start.checked_sub(line.base);
        let focus = match start {
            Some(start) if end - start <= MAX_WINDOW_MATCH => start..end,
            Some(start) => start..start,
            None => end..end,
        };
        let excerpt = excerpt_range(bytes, focus, self.limits.line_bytes.min(MAX_LINE_TEXT));
        line.preview_start = line.base + excerpt.start;
        line.preview.clear();
        line.preview.extend_from_slice(&bytes[excerpt]);
        false
    }

    fn visit(&mut self, line: &[u8]) -> bool {
        if self.cancel.check().is_err() {
            return true;
        }
        // PDF extractors separate pages with a form feed.
        if self.pages && line == b"\x0c" {
            self.page += 1;
            return false;
        }
        self.number += 1;
        let found = std::iter::once(self.matcher)
            .chain(self.alternatives.iter().map(|filter| &filter.matcher))
            .filter_map(|matcher| matcher.find(line))
            .min_by_key(|m| m.start())
            .map(|m| m.range());
        self.collect(line, 0, line.len(), found)
    }

    fn preview<'b>(&self, line: &'b [u8]) -> (&'b [u8], bool) {
        let end = line
            .len()
            .min(MAX_LINE_TEXT)
            .min(self.limits.line_bytes)
            .min(self.limits.total_bytes - self.bytes);
        // A byte limit can land inside a UTF-8 scalar.
        let mut boundary = end;
        while boundary > 0 && line.get(boundary).is_some_and(|b| *b & 0xc0 == 0x80) {
            boundary -= 1;
        }
        (&line[..boundary], end < line.len())
    }

    fn remember(&mut self, text: &[u8], truncated: bool) {
        if self.limits.before == 0 {
            return;
        }
        let mut line = if self.before.len() == self.limits.before {
            self.before.pop_front().unwrap()
        } else {
            ContextLine::default()
        };
        let (text, clipped) = self.preview(text);
        line.number = self.number;
        line.page = self.pages.then_some(self.page);
        line.text.clear();
        line.text.extend_from_slice(text);
        line.truncated = truncated || clipped;
        self.before.push_back(line);
    }

    fn begin_match(&mut self) -> bool {
        if self.limits.count == 0 {
            self.matches.count = 1;
            self.matches.truncated = true;
            return true;
        }
        while let Some(line) = self.before.pop_front() {
            if self.record(
                line.number,
                line.page,
                &line.text,
                true,
                line.truncated,
                None,
            ) {
                return true;
            }
        }
        self.after = self.limits.after;
        false
    }

    fn location(&self, found: Range<usize>, preview_start: usize) -> MatchLocation {
        MatchLocation {
            match_start: found.start,
            match_end: found.end,
            byte_offset: self.line_offset + found.start,
            preview_start,
        }
    }

    fn only_match(&mut self, text: &[u8], found: Range<usize>) -> bool {
        self.matches.count += 1;
        if self.limits.count_only {
            return false;
        }
        let location = self.location(found.clone(), found.start);
        self.record(
            self.number,
            self.pages.then_some(self.page),
            text,
            false,
            false,
            Some(location),
        )
    }

    fn collect(
        &mut self,
        text: &[u8],
        mut origin: usize,
        len: usize,
        found: Option<Range<usize>>,
    ) -> bool {
        let page = self.pages.then_some(self.page);
        if found.is_some() != self.limits.invert {
            if self.begin_match() {
                return true;
            }
            if self.limits.only_matching && !self.limits.invert {
                let matcher = self.matcher;
                return matcher
                    .find_iter(text)
                    .any(|m| self.only_match(m.as_bytes(), m.range()));
            }
            self.matches.count += 1;
            if self.limits.count_only {
                return false;
            }
            let limit = MAX_LINE_TEXT
                .min(self.limits.line_bytes)
                .min(self.limits.total_bytes - self.bytes);
            let mut text = text;
            if text.len() > limit
                && let Some(range) = &found
            {
                let start = range.start.saturating_sub(origin).min(text.len());
                let end = range.end.saturating_sub(origin).min(text.len());
                let excerpt = excerpt_range(text, start..end, limit);
                origin += excerpt.start;
                text = &text[excerpt];
            }
            let location = found.map(|range| self.location(range, origin));
            self.record(
                self.number,
                page,
                text,
                false,
                origin + text.len() < len,
                location,
            )
        } else if self.after > 0 {
            self.after -= 1;
            self.record(self.number, page, text, true, text.len() < len, None)
        } else {
            self.remember(text, text.len() < len);
            false
        }
    }

    fn record(
        &mut self,
        line_number: usize,
        page: Option<usize>,
        text: &[u8],
        is_context: bool,
        omitted_end: bool,
        location: Option<MatchLocation>,
    ) -> bool {
        if self.matches.lines.len() == self.limits.count || self.bytes == self.limits.total_bytes {
            self.matches.truncated = true;
            return true;
        }
        let (text, clipped) = if self.limits.only_matching && !self.limits.invert && !is_context {
            (text, false)
        } else {
            self.preview(text)
        };
        let text = String::from_utf8_lossy(text).into_owned();
        self.bytes = self
            .bytes
            .saturating_add(text.len())
            .min(self.limits.total_bytes);
        self.matches.lines.push(MatchLine {
            line_number,
            page,
            text,
            is_context,
            truncated: omitted_end
                || clipped
                || (!self.limits.only_matching
                    && location.as_ref().is_some_and(|m| m.preview_start != 0)),
            omitted_end: omitted_end || clipped,
            location,
        });
        false
    }
}

impl Scanner {
    pub fn matches(
        &mut self,
        p: &Path,
        exclude_hidden: bool,
        cancel: &Cancellation<'_>,
    ) -> Result<bool> {
        self.matches_narrowed(p, exclude_hidden, cancel, false)
    }

    pub fn matches_narrowed(
        &mut self,
        p: &Path,
        exclude_hidden: bool,
        cancel: &Cancellation<'_>,
        narrowed: bool,
    ) -> Result<bool> {
        self.scan(p, exclude_hidden, cancel, None, narrowed)
    }

    pub fn matching_lines(
        &mut self,
        p: &Path,
        exclude_hidden: bool,
        cancel: &Cancellation<'_>,
        limits: LineLimits,
        alternatives: &[Filter],
    ) -> Result<LineMatches> {
        self.matching_lines_narrowed(p, exclude_hidden, cancel, limits, alternatives, false)
    }

    fn matching_lines_narrowed(
        &mut self,
        p: &Path,
        exclude_hidden: bool,
        cancel: &Cancellation<'_>,
        limits: LineLimits,
        alternatives: &[Filter],
        narrowed: bool,
    ) -> Result<LineMatches> {
        cancel.check()?;
        let filter = self.filter.clone();
        let pages = p
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
        let mut lines = Lines::new(&filter, alternatives, cancel, limits, pages)?;
        let result = self.scan(p, exclude_hidden, cancel, Some(&mut lines), narrowed);
        cancel.check()?;
        result?;
        lines.check_limit()?;
        Ok(lines.matches)
    }

    fn scan(
        &mut self,
        p: &Path,
        exclude_hidden: bool,
        cancel: &Cancellation<'_>,
        mut lines: Option<&mut Lines<'_>>,
        narrowed: bool,
    ) -> Result<bool> {
        cancel.check()?;
        if lines.is_none() && self.filter.line_based {
            let lines = self.matching_lines_narrowed(
                p,
                exclude_hidden,
                cancel,
                LineLimits::FIRST_MATCH,
                &[],
                narrowed,
            )?;
            return Ok(lines.truncated);
        }
        let ext = p
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        if has_extension(BINARY, &ext) {
            return Ok(false);
        }
        let Some(mut file) = self
            .filter
            .access
            .open(p, exclude_hidden, false, narrowed)?
        else {
            return Ok(false);
        };
        let document = ext == "pdf" || has_extension(OFFICE, &ext);
        let size = if document { file.metadata()?.len() } else { 0 };
        let isolated = document && worker::isolates(&ext, size);
        if isolated && ext == "pdf" {
            // Keep the length and contents stable while the worker maps the file.
            drop(file);
            let Some(stable) = self.filter.access.open(p, exclude_hidden, true, narrowed)? else {
                return Ok(false);
            };
            file = stable;
        }
        let matcher = &self.filter.matcher;
        if document {
            let pdf_lines = ext == "pdf" && lines.is_some();
            let timeout = self.filter.access.document_timeout;
            let scan = |visit: &mut dyn FnMut(&str) -> bool| {
                if isolated {
                    return worker::matches(&file, &ext, pdf_lines, cancel, timeout, visit);
                }
                // Small documents keep the in-process fast path. Library calls
                // can only be interrupted at the reader's cancellation checks.
                let timed = cancel.with_timeout(timeout);
                let result = if ext == "pdf" {
                    pdf::matches(&file, pdf_lines, &timed, visit)
                } else {
                    office::matches(&file, &ext, &timed, visit)
                };
                timed.check()?;
                result
            };
            let visit = |lines: &mut Option<&mut Lines<'_>>, text: &[u8]| {
                lines
                    .as_deref_mut()
                    .map_or_else(|| matcher.is_match(text), |lines| lines.chunk(text, true))
            };
            let Some(cache) = self
                .cache
                .get_or_insert_with(|| {
                    (self.filter.cache_mib > 0)
                        .then(|| cache::Cache::open(self.filter.cache_mib).ok())
                        .flatten()
                })
                .as_mut()
            else {
                return scan(&mut |s| visit(&mut lines, s.as_bytes()));
            };
            let Some(stamp) = cache::file_stamp(&file) else {
                return scan(&mut |s| visit(&mut lines, s.as_bytes()));
            };
            let key = document_key(p, &ext, pdf_lines);
            if let Ok(Some(matched)) =
                cache.lookup(&key, &stamp, cancel, |text| visit(&mut lines, text))
            {
                return Ok(matched);
            }
            if let Some(lines) = lines.as_deref_mut() {
                // A damaged cache entry can fail after yielding some text.
                lines.reset();
            }
            let mut matched = false;
            let mut first_match = None;
            let mut body = Some(Vec::new());
            let result = scan(&mut |s| {
                if let Some(lines) = lines.as_deref_mut() {
                    if lines.chunk(s.as_bytes(), true) {
                        return true;
                    }
                } else {
                    matched = matched || matcher.is_match(s.as_bytes());
                }
                if matched
                    && (size >= 1024 * 1024
                        || first_match.get_or_insert_with(Instant::now).elapsed()
                            >= Duration::from_millis(15))
                {
                    return true;
                }
                if !s.is_empty()
                    && let Some(bytes) = &mut body
                {
                    let added = size_of::<u32>() + s.len();
                    if bytes.len() + added <= cache.body_limit() && bytes.try_reserve(added).is_ok()
                    {
                        bytes.extend_from_slice(&(s.len() as u32).to_le_bytes());
                        bytes.extend_from_slice(s.as_bytes());
                    } else {
                        body = None;
                    }
                }
                matched && body.is_none()
            });
            cancel.check()?;
            if matches!(result, Ok(false))
                && let Some(body) = body
                && cache::file_stamp(&file) == Some(stamp)
            {
                let _ = cache.save(key, stamp, &body);
            }
            return if matched { Ok(true) } else { result };
        }
        if let Some(lines) = lines {
            return self.read_buffers.scan(
                file,
                !has_extension(TEXT, &ext),
                cancel,
                |bytes, eof| lines.chunk(bytes, eof),
            );
        }
        let context = self.filter.context;
        let mut tail = Vec::new();
        self.read_buffers
            .scan(file, !has_extension(TEXT, &ext), cancel, |bytes, eof| {
                tail.extend_from_slice(bytes);
                // At least one complete following scalar disambiguates a word boundary at a read boundary.
                let valid = matcher
                    .find_iter(&tail)
                    .any(|m| eof || m.end() + 4 <= tail.len());
                if !valid && tail.len() > context {
                    let start = tail.len() - context;
                    tail.copy_within(start.., 0);
                    tail.truncate(context);
                }
                valid
            })
    }
}

fn document_key(path: &Path, ext: &str, pdf_lines: bool) -> Vec<u8> {
    // The path already identifies the format. An odd-length suffix separates
    // these keys from legacy UTF-16 paths. Preserve the existing PDF v2 keys.
    let version = match ext {
        "pdf" => 2, // CJK font decoding
        "doc" => 1,
        "docx" | "docm" => 1,
        "xls" => 1,
        "xlsx" | "xlsm" => 1,
        "ppt" => 1,
        "pptx" | "pptm" => 1,
        "hwp" => 1,
        "hwpx" => 1,
        "odt" | "ods" | "odp" => 1,
        "rtf" => 1,
        _ => unreachable!("unsupported document format"),
    };
    let mut key = crate::index::raw(path.as_os_str());
    key.extend_from_slice(&[0, version, u8::from(pdf_lines)]);
    key
}

#[test]
fn every_document_format_has_a_versioned_text_key() {
    for ext in OFFICE.split_whitespace().chain(["pdf"]) {
        let path = std::path::PathBuf::from(format!("sample.{ext}"));
        let raw = crate::index::raw(path.as_os_str());
        let key = document_key(&path, ext, false);
        assert_eq!(&key[..raw.len()], raw);
        assert_eq!(key.len(), raw.len() + 3);
        if ext == "pdf" {
            assert_eq!(&key[raw.len()..], [0, 2, 0]);
            assert_ne!(key, document_key(&path, ext, true));
        }
    }
}

pub fn run_worker(ext: &str) -> Result<()> {
    worker::run(ext)
}

#[cfg(test)]
mod tests {
    use super::{Cancellation, Filter, LineLimits, Lines, MAX_PENDING_LINE};
    use std::sync::atomic::AtomicBool;

    #[test]
    fn long_line_ranges_follow_regex_priority_across_windows() {
        let input = format!(
            "{}start 123 한글 end {} end!",
            "가".repeat(87_240),
            "x".repeat(600_000)
        );
        let stop = AtomicBool::new(false);
        let cancel = Cancellation::new(&stop, &stop);
        for pattern in [
            r"start.*end",
            r"start.*?end",
            r"start.*missing|한글",
            r"start.*end|한글",
            r"start 123|start",
            r"start|start 123",
            r"\b한글\b",
            r"end!$",
            r"$",
        ] {
            let filter = Filter::rg(pattern, true, false, 0).unwrap();
            let expected = filter.matcher.find(input.as_bytes()).unwrap();
            let mut scan = Lines::new(&filter, &[], &cancel, LineLimits::UNLIMITED, false).unwrap();
            for block in input.as_bytes().chunks(32_768) {
                assert!(!scan.chunk(block, false));
            }
            assert!(!scan.chunk(&[], true));
            let line = &scan.matches.lines[0];
            let loc = line.location.as_ref().unwrap();
            assert_eq!(
                loc.match_start..loc.match_end,
                expected.range(),
                "{pattern}"
            );
            assert!(input[loc.preview_start..].starts_with(&line.text));
            if expected.len() < 100 {
                assert!(loc.preview_start <= expected.start());
                assert!(loc.preview_start + line.text.len() >= expected.end());
            }
        }
    }

    #[test]
    fn only_matching_streams_bounded_patterns_without_repeating_overlaps() {
        let stop = AtomicBool::new(false);
        let cancel = Cancellation::new(&stop, &stop);
        let input = format!(
            "{}ababa 한글 {} aba",
            "x".repeat(MAX_PENDING_LINE - 9),
            "x".repeat(600_000)
        );
        let limits = LineLimits {
            only_matching: true,
            ..LineLimits::UNLIMITED
        };
        for pattern in [
            r"aba|ba",
            r"^x|aba|한글|a$",
            r"\b한글\b",
            r"ab(?:ab)?a",
            r"^|aba|$",
        ] {
            let filter = Filter::rg(pattern, true, false, 0).unwrap();
            let mut scan = Lines::new(&filter, &[], &cancel, limits, false).unwrap();
            for block in input.as_bytes().chunks(8192) {
                assert!(!scan.chunk(block, false));
                assert!(scan.pending.len() <= MAX_PENDING_LINE);
            }
            scan.chunk(&[], true);
            let expected = filter
                .matcher
                .find_iter(input.as_bytes())
                .map(|m| m.range())
                .collect::<Vec<_>>();
            let actual = scan
                .matches
                .lines
                .iter()
                .map(|line| {
                    let loc = line.location.as_ref().unwrap();
                    assert_eq!(line.text, input[loc.match_start..loc.match_end]);
                    loc.match_start..loc.match_end
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{pattern}");
        }
    }

    #[test]
    fn rg_filter_matches_each_line_with_case_and_word_options() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.txt");
        std::fs::write(&path, "first line\nERROR 42\nlast line\n").unwrap();
        let request = AtomicBool::new(false);
        let finished = AtomicBool::new(false);
        let cancel = Cancellation::new(&request, &finished);
        let matches = |pattern: &str, case: bool, word: bool| {
            let mut scanner = Filter::rg(pattern, case, word, 0).unwrap().scanner();
            scanner.matches(&path, false, &cancel).unwrap()
        };
        assert!(matches("^ERROR", true, false));
        assert!(!matches("^error", true, false));
        assert!(matches("^error", false, false));
        assert!(!matches("ERR", true, true));
        assert!(matches("ERROR", true, true));
    }
}
