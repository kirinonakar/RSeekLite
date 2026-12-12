use crate::{config::DEVELOPMENT_FOLDERS, content, index};
use anyhow::{Context, Result, bail, ensure};
use regex::RegexBuilder;
use rusqlite::{
    Connection,
    functions::FunctionFlags,
    params_from_iter,
    types::{Value, ValueRef},
};
use serde::Serialize;
use std::{
    collections::{HashMap, hash_map::Entry},
    ffi::{OsStr, OsString},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration as Span, Instant},
};

mod advanced;
mod body;
pub(crate) use body::preview as preview_lines;
mod properties;
mod syntax;
mod text;
use text::Mode;
pub(crate) mod values;
use syntax::Expr;
pub(crate) use syntax::{key as query_key, local_key as query_key_name};

#[derive(Clone)]
pub enum FileFilter {
    Files,
    Folders,
    Text,
    Office,
    Pdf,
    Custom(String),
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct FileTypes {
    pub files: bool,
    pub folders: bool,
    pub extensions: Vec<String>,
}

impl FileTypes {
    pub fn from_filters(filters: &[FileFilter]) -> Result<Self> {
        let mut types = Self {
            files: filters.is_empty(),
            folders: filters.is_empty(),
            extensions: Vec::new(),
        };
        for filter in filters {
            let preset = match filter {
                FileFilter::Files => {
                    types.files = true;
                    continue;
                }
                FileFilter::Folders => {
                    types.folders = true;
                    continue;
                }
                FileFilter::Text => content::TEXT,
                FileFilter::Office => content::OFFICE,
                FileFilter::Pdf => "pdf",
                FileFilter::Custom(list) => {
                    if !list.trim().is_empty() || filters.len() == 1 {
                        types.extensions.extend(content::parse_extensions(list)?);
                    }
                    continue;
                }
            };
            types
                .extensions
                .extend(preset.split_whitespace().map(str::to_owned));
        }
        Ok(types)
    }

    pub fn restrict_extensions(&mut self, extensions: Vec<String>) {
        if self.files {
            self.extensions = extensions;
        } else {
            self.extensions.retain(|ext| extensions.contains(ext));
        }
        self.files = false;
        self.folders = false;
    }
}

pub(crate) fn query_extensions(value: &str) -> impl Iterator<Item = String> {
    value
        .split(';')
        .map(|s| s.trim_start_matches('.').to_lowercase())
}

#[derive(Clone)]
pub enum ContentSearch {
    SelectedTypes(String),
    Preset(content::Request),
}

#[derive(Clone, Default)]
pub struct Options {
    pub case: bool,
    pub word: bool,
    pub regex: bool,
    pub path: bool,
    pub sort: String,
    pub desc: bool,
    pub files: Vec<FileFilter>,
    pub exclude_dev: bool,
    pub(crate) incremental: bool,
    pub exclude_hidden: bool,
    pub folder: Option<PathBuf>,
    /// The folder was filled in from the process directory, so cloud files stay unread.
    pub folder_implicit: bool,
    pub(crate) allow_root: Option<Arc<content::SearchRoot>>,
    pub content: Option<ContentSearch>,
    pub document_cache_mib: Option<u32>,
    pub document_timeout_seconds: Option<u32>,
    pub(crate) rg_directories: bool,
}
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SearchStats {
    pub searched: bool,
    pub skipped: u64,
    pub timed_out: u64,
    pub overlong: u64,
    pub read_error: bool,
    pub mapped: bool,
}

impl SearchStats {
    pub fn engine(self) -> &'static str {
        if self.mapped { "mmap" } else { "sqlite" }
    }
}

pub struct Plan {
    inline_timeouts: Option<Arc<AtomicU64>>,
    pub sql: String,
    pub args: Vec<Value>,
    body: Option<content::Filter>,
    check_hidden_on_disk: bool,
    limit: Option<u64>,
}

pub(crate) fn preview_filters(query: &str, opt: &Options) -> Result<Vec<content::Filter>> {
    let cache_mib = opt
        .document_cache_mib
        .unwrap_or(crate::config::Config::DEFAULT_DOCUMENT_CACHE_MIB);
    let expression = syntax::parse(query, opt)?;
    let access = read_policy(opt).with_cloud(cloud_selector(&expression, opt).is_some());
    let mut filters = Vec::new();
    if let Some(ContentSearch::SelectedTypes(text)) = &opt.content {
        let filter = if opt.regex {
            content::Filter::rg(text, opt.case, opt.word, cache_mib)?
        } else {
            content::Filter::new(text, opt.case, opt.word, cache_mib)?
        };
        filters.push(filter.with_access(access.clone()));
    }
    let mut terms = Vec::new();
    expression.visit_terms(false, &mut |term, inverted| {
        if !inverted {
            terms.push(term);
        }
    });
    for term in terms {
        let mut mode = Mode::from_options(opt);
        let term = mode.modifiers(term);
        if let Some((key, value)) = query_key(term)
            && query_key_name(key) == "content"
            && mode.directory != Some(true)
        {
            filters.push(
                advanced::content_filter(value, mode, cache_mib)?.with_access(access.clone()),
            );
        }
    }
    Ok(filters)
}

fn cloud_selector(expr: &Expr, opt: &Options) -> Option<Expr> {
    match expr {
        Expr::Not(_) => None,
        Expr::And(terms) => {
            let selected: Vec<_> = terms
                .iter()
                .filter_map(|term| cloud_selector(term, opt))
                .collect();
            (!selected.is_empty()).then_some(Expr::And(selected))
        }
        Expr::Or(terms) => Some(Expr::Or(
            terms
                .iter()
                .map(|term| cloud_selector(term, opt))
                .collect::<Option<_>>()?,
        )),
        Expr::Term(term) => {
            let mut mode = Mode::from_options(opt);
            let value = mode.modifiers(term);
            let (key, pattern) = query_key(value).unwrap_or(("", value));
            (!mode.regex
                && matches!(
                    query_key_name(key).as_str(),
                    "" | "name"
                        | "stem"
                        | "basename"
                        | "namepart"
                        | "initial"
                        | "parent"
                        | "ancestor"
                        | "pathpart"
                        | "location"
                        | "loc"
                )
                && pattern.chars().any(char::is_alphanumeric)
                && wildcard_extension(pattern).is_none())
            .then(|| Expr::Term(term.clone()))
        }
    }
}

pub(crate) fn read_policy(opt: &Options) -> content::ReadPolicy {
    let mut policy = content::ReadPolicy::new(
        (opt.folder.is_some() && !opt.folder_implicit) || opt.allow_root.is_some(),
        opt.allow_root.clone(),
    );
    if let Some(seconds) = opt.document_timeout_seconds {
        policy.document_timeout = Span::from_secs(seconds.max(1).into());
    }
    policy
}
pub(crate) fn clauses(query: &str, options: &Options) -> Result<Option<Vec<Vec<(String, bool)>>>> {
    let expr = syntax::parse(query, options)?;
    Ok(if matches!(&expr, Expr::And(terms) if terms.is_empty()) {
        Some(Vec::new())
    } else {
        expr.clauses(false)
    })
}

pub(crate) fn text_pattern(value: &str, options: &Options) -> Result<Option<regex::Regex>> {
    let pattern = if options.regex {
        (!options.path)
            .then(|| unescape_pasted_filename_regex(value))
            .flatten()
            .unwrap_or_else(|| value.to_owned())
    } else if value.contains(['*', '?']) {
        format!(
            "(?s)^{}$",
            regex::escape(value)
                .replace(r"\*", ".*")
                .replace(r"\?", ".")
        )
    } else if options.word {
        format!(r"\b{}\b", regex::escape(value))
    } else {
        return Ok(None);
    };
    Ok(Some(
        RegexBuilder::new(&pattern)
            .case_insensitive(!options.case)
            .size_limit(4 << 20)
            .build()?,
    ))
}

fn unescape_pasted_filename_regex(value: &str) -> Option<String> {
    use regex_syntax::ast::{Ast, parse::Parser};

    if !value.contains(r".\*") || !value.contains(r"\\.") {
        return None;
    }
    // A pasted pattern can escape both the wildcard and the extension dot.
    // Recognize that pair only as mandatory tokens outside character classes
    // and alternatives. A literal asterisk cannot occur in a Windows filename.
    let ast = Parser::new().parse(value).ok()?;
    let Ast::Concat(concat) = &ast else {
        return None;
    };
    let pairs = concat
        .asts
        .windows(2)
        .map(|pair| pair[0].span().start.offset..pair[1].span().end.offset);
    let wildcard = pairs.clone().find(|p| &value[p.clone()] == r".\*")?;
    let dot = pairs
        .filter(|p| p.start >= wildcard.end)
        .find(|p| &value[p.clone()] == r"\\.")?;
    Some(format!(
        "{}.*{}\\.{}",
        &value[..wildcard.start],
        &value[wildcard.end..dot.start],
        &value[dot.end..]
    ))
}

pub(crate) fn wildcard_extension(value: &str) -> Option<&str> {
    value
        .strip_prefix("*.")
        .filter(|ext| !ext.is_empty() && !ext.contains(['*', '?', '.']))
}
pub(crate) fn attribute_enabled(value: &str) -> Result<bool> {
    match value {
        "1" | "yes" | "true" | "" => Ok(true),
        "0" | "no" | "false" => Ok(false),
        _ => bail!("Invalid attribute filter"),
    }
}

pub(crate) fn drive_prefix(value: &str) -> String {
    format!("{}:", value.trim_end_matches(['\\', ':']).to_lowercase())
}

const INITIALS: [char; 19] = [
    'ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ',
    'ㅌ', 'ㅍ', 'ㅎ',
];

fn initial_index(c: char) -> Option<usize> {
    match c {
        'ᄀ'..='ᄒ' => Some((c as u32 - 0x1100) as usize),
        'ㄱ'..='ㅎ' => INITIALS.iter().position(|&initial| initial == c),
        _ => None,
    }
}

pub(crate) struct HangulInitials {
    pattern: regex::bytes::Regex,
    syllable_lead: Option<u8>,
}

impl HangulInitials {
    pub(crate) fn new(query: &str) -> Result<Self> {
        ensure!(
            !query.is_empty(),
            "Enter one or more Hangul initials after initial:"
        );
        let mut pattern = String::new();
        let mut syllable_lead = None;
        for (i, initial) in query.chars().enumerate() {
            let index = initial_index(initial)
                .context("initial: accepts only Hangul initial consonants")?;
            let offset = index as u32;
            let first = char::from_u32(0xac00 + offset * 588).unwrap();
            let last = char::from_u32(first as u32 + 587).unwrap();
            let leading = char::from_u32(0x1100 + offset).unwrap();
            let compatibility = INITIALS[index];
            if i == 0 {
                let first = first.encode_utf8(&mut [0; 4]).as_bytes()[0];
                let last = last.encode_utf8(&mut [0; 4]).as_bytes()[0];
                syllable_lead = (first == last).then_some(first);
            } else {
                // Decomposed syllables contain medial and trailing jamo.
                pattern.push_str("[ᅡ-ᅵᆨ-ᇂ]*");
            }
            pattern.push_str(&format!("[{first}-{last}{compatibility}{leading}]"));
        }
        Ok(Self {
            pattern: regex::bytes::Regex::new(&pattern)?,
            syllable_lead,
        })
    }

    pub(crate) fn find(&self, text: &[u8]) -> Option<Range<usize>> {
        let start = match self.syllable_lead {
            // U+1100 (leading jamo) and U+3131 (compatibility jamo).
            Some(lead) => memchr::memchr3(0xe1, 0xe3, lead, text)?,
            None => 0,
        };
        self.pattern
            .find(&text[start..])
            .map(|m| start + m.start()..start + m.end())
    }

    pub(crate) fn matches(&self, name: &[u8]) -> bool {
        self.find(name).is_some() && std::str::from_utf8(name).is_ok()
    }
}

pub(crate) struct NameRelevance(Vec<String>);

impl NameRelevance {
    pub(crate) fn new<'a>(
        terms: impl IntoIterator<Item = (&'a str, bool)>,
        options: &Options,
    ) -> Self {
        let mut names = Vec::new();
        if !options.regex {
            for (token, inverted) in terms {
                if inverted {
                    continue;
                }
                let name = match query_key(token) {
                    Some((key, value))
                        if matches!(query_key_name(key).as_str(), "file" | "folder" | "name") =>
                    {
                        value
                    }
                    None if !options.path && !token.contains('\\') => token,
                    _ => continue,
                };
                if !name.is_empty() && !name.contains(['*', '?']) {
                    names.push(if options.case {
                        name.into()
                    } else {
                        name.to_lowercase()
                    });
                }
            }
        }
        Self(names)
    }

    // Lower scores sort first. Windows filename separators, including
    // underscores, delimit words for this ranking.
    pub(crate) fn score(&self, name: &str) -> u8 {
        let stem = Path::new(name).file_stem().and_then(OsStr::to_str);
        let mut best = 4;
        for term in &self.0 {
            if name == term || stem == Some(term.as_str()) {
                return 0;
            }
            if name.starts_with(term) {
                best = best.min(1);
            } else {
                for (start, found) in name.match_indices(term) {
                    let end = start + found.len();
                    let before = name[..start].chars().next_back();
                    let after = name[end..].chars().next();
                    let word = before.is_none_or(|c| !c.is_alphanumeric())
                        && after.is_none_or(|c| !c.is_alphanumeric());
                    best = best.min(if word { 2 } else { 3 });
                    if word {
                        break;
                    }
                }
            }
        }
        best
    }
}

struct Compiler<'a> {
    inline_timeouts: Option<Arc<AtomicU64>>,
    db: &'a Connection,
    opt: &'a Options,
    tri: bool,
    args: Vec<Value>,
    path: bool,
    functions: usize,
    count: Option<u64>,
    cancel: Arc<AtomicBool>,
    ctes: Vec<String>,
    access: content::ReadPolicy,
    cloud_selector: Option<Expr>,
}
impl Compiler<'_> {
    fn arg(&mut self, v: impl Into<Value>) -> String {
        self.args.push(v.into());
        format!("?{}", self.args.len())
    }
    fn extension_args(&mut self, extensions: impl IntoIterator<Item = impl AsRef<str>>) -> String {
        extensions
            .into_iter()
            .map(|ext| self.arg(ext.as_ref().to_owned()))
            .collect::<Vec<_>>()
            .join(",")
    }
    fn file_extensions(&mut self, extensions: impl IntoIterator<Item = impl AsRef<str>>) -> String {
        let values = self.extension_args(extensions);
        if values.is_empty() {
            return "0".into();
        }
        format!("(f.attr & 16)=0 AND f.ext IS NOT NULL AND f.ext IN ({values})")
    }
    fn exclude_extensions(
        &mut self,
        extensions: impl IntoIterator<Item = &'static str>,
    ) -> String {
        let values = self.extension_args(extensions);
        format!("(f.ext IS NULL OR f.ext NOT IN ({values}))")
    }
    fn content_text(&mut self) -> String {
        self.exclude_extensions(content::OFFICE.split_whitespace().chain(["pdf"]))
    }
    fn expression(&mut self, expr: &Expr) -> Result<String> {
        Ok(match expr {
            Expr::Term(value) if self.opt.regex => self.text(value, self.opt.path)?,
            Expr::Term(value) => self.term(value)?,
            Expr::Not(inner) => format!("(NOT ({}))", self.expression(inner)?),
            Expr::And(terms) | Expr::Or(terms) => {
                if terms.is_empty() {
                    return Ok("1".into());
                }
                let join = if matches!(expr, Expr::And(_)) {
                    " AND "
                } else {
                    " OR "
                };
                let terms = terms
                    .iter()
                    .map(|term| Ok(format!("({})", self.expression(term)?)))
                    .collect::<Result<Vec<_>>>()?;
                format!("({})", terms.join(join))
            }
        })
    }

    fn numeric(&mut self, field: &str, test: values::NumericTest) -> String {
        let terms = test
            .ranges
            .into_iter()
            .map(|range| match range {
                values::Interval::Unknown => format!("{field} IS NULL"),
                values::Interval::Range {
                    first,
                    last,
                    invert,
                } => {
                    let condition = match (first, last) {
                        (i64::MIN, i64::MAX) => format!("{field}={field}"),
                        (i64::MIN, last) => format!("{field}<={}", self.arg(last)),
                        (first, i64::MAX) => format!("{field}>={}", self.arg(first)),
                        (first, last) if first == last => format!("{field}={}", self.arg(first)),
                        (first, last) => {
                            format!("{field} BETWEEN {} AND {}", self.arg(first), self.arg(last))
                        }
                    };
                    if invert {
                        format!("NOT ({condition})")
                    } else {
                        condition
                    }
                }
            })
            .collect::<Vec<_>>();
        format!("({})", terms.join(" OR "))
    }

    fn term(&mut self, term: &str) -> Result<String> {
        let mut mode = Mode::from_options(self.opt);
        let value = mode.modifiers(term);
        let condition = self.function(value, mode)?;
        Ok(match mode.directory {
            Some(directory) => format!(
                "((f.attr & 16){}0 AND ({condition}))",
                if directory { "!=" } else { "=" }
            ),
            None => condition,
        })
    }

    fn function(&mut self, term: &str, mut mode: Mode) -> Result<String> {
        let (key, v) = query_key(term).unwrap_or(("", term));
        let key = query_key_name(key);
        match key.as_str() {
            "ext" => {
                if !mode.case
                    && !v.contains(['?', '*'])
                    && v.split(';').all(|extension| !extension.is_empty())
                {
                    return Ok(self.file_extensions(query_extensions(v)));
                }
                let ext = "coalesce(file_extension(f.name),'')";
                let v = v
                    .split(';')
                    .map(|extension| extension.trim_start_matches("*.").trim_start_matches('.'));
                return Ok(format!(
                    "((f.attr & 16)=0 AND ({}))",
                    self.matches_text(ext, v, mode.exact(), false)?
                ));
            }
            "name" => {
                mode.path = Some(false);
                return self.name(v, mode);
            }
            "initial" => {
                let initials = HangulInitials::new(v)?;
                let function =
                    self.text_function(move |name| Ok(initials.matches(name.as_bytes()?)))?;
                return Ok(format!("{function}(f.name)"));
            }
            "drive" => {
                self.path = true;
                let a = self.arg(drive_prefix(v));
                return Ok(format!("lower(substr({FULL_PATH},1,2))={a}"));
            }
            "size" => return Ok(self.numeric("f.size", values::sizes(v)?)),
            "dm" | "dc" => {
                let column = if key == "dm" { "f.mtime" } else { "f.ctime" };
                return Ok(self.numeric(column, values::dates(v)?));
            }
            "attributes" => {
                let mask = self.arg(i64::from(values::attributes(v)?));
                return Ok(format!("(f.attr & {mask})={mask}"));
            }
            "hidden" | "system" => {
                let bit = if key == "hidden" { 2 } else { 4 };
                let op = if attribute_enabled(v)? { "!=" } else { "=" };
                return Ok(format!("(f.attr & {bit}){op}0"));
            }
            "" => return self.name(v, mode),
            _ => {}
        }
        self.advanced_term(&key, v, mode)
    }

    fn text(&mut self, value: &str, path: bool) -> Result<String> {
        let mut mode = Mode::from_options(self.opt);
        mode.path = Some(path);
        self.name(value, mode)
    }

    fn name(&mut self, value: &str, mode: Mode) -> Result<String> {
        let path = mode.path.unwrap_or(
            !mode.regex
                && (value.contains('\\')
                    || value.as_bytes().get(1) == Some(&b':')
                        && value.as_bytes()[0].is_ascii_alphabetic()),
        );
        let field = if path {
            self.path = true;
            FULL_PATH
        } else {
            "f.name"
        };
        if !mode.simple() || value.contains(['*', '?']) {
            let condition = self.matches_text(field, [value], mode, path)?;
            if !path
                && mode.simple()
                && let Some(ext) = wildcard_extension(value)
            {
                let a = self.arg(ext.to_lowercase());
                return Ok(format!("(f.ext IS NOT NULL AND f.ext={a} AND {condition})"));
            }
            return Ok(condition);
        }
        let folded = value.to_lowercase();
        let indexed = !path
            && self.tri
            && (!mode.case || value.is_ascii())
            && folded.chars().count() >= 3
            && !folded.contains('\0');
        let mut terms = Vec::new();
        if indexed {
            let chars: Vec<_> = folded.chars().collect();
            let mut grams = Vec::new();
            for i in [0, (chars.len() - 3) / 2, chars.len() - 3] {
                let gram: String = chars[i..i + 3].iter().collect();
                let token = format!("\"{}\"", gram.replace('"', "\"\""));
                if !grams.contains(&token) {
                    grams.push(token);
                }
            }
            let a = self.arg(grams.join(" AND "));
            terms.push(format!(
                "f.id IN (SELECT rowid FROM grams WHERE grams MATCH {a})"
            ));
        }
        let (field, value) = match (path, mode.case) {
            (false, false) => ("f.fold".into(), folded),
            (true, false) => (format!("fold({field})"), folded),
            (_, true) => (field.into(), value.to_owned()),
        };
        let arg = self.arg(value);
        terms.push(format!("instr({field},{arg})"));
        Ok(format!("({})", terms.join(" AND ")))
    }

    fn matches_text<'v>(
        &mut self,
        field: &str,
        values: impl IntoIterator<Item = &'v str>,
        mode: Mode,
        path: bool,
    ) -> Result<String> {
        let patterns = values
            .into_iter()
            .map(|value| mode.pattern(value, path))
            .collect::<Result<Vec<_>>>()?;
        let function = self.text_function(move |value| {
            if matches!(value, ValueRef::Null) {
                return Ok(false);
            }
            let input = value.as_str()?;
            let normalized;
            let input = if mode.normalizes() {
                normalized = mode.normalize(input);
                normalized.as_str()
            } else {
                input
            };
            Ok(patterns.iter().any(|pattern| pattern.is_match(input)))
        })?;
        Ok(format!("{function}({field})"))
    }

    fn text_function(
        &mut self,
        test: impl Fn(ValueRef<'_>) -> rusqlite::Result<bool> + Send + std::panic::UnwindSafe + 'static,
    ) -> Result<String> {
        self.functions += 1;
        let name = format!("test_{}", self.functions);
        self.db.create_scalar_function(
            name.as_str(),
            1,
            FunctionFlags::SQLITE_DETERMINISTIC,
            move |ctx| test(ctx.get_raw(0)),
        )?;
        Ok(name)
    }
}
fn directory_paths(source: &str, restriction: &str) -> String {
    format!(
        "t(id,path) AS MATERIALIZED (
            SELECT 0,'' UNION ALL
            SELECT f.id, CASE WHEN f.parent=0 THEN f.name ELSE rtrim(t.path,'\\')||'\\'||f.name END
            FROM {source} f JOIN t ON f.parent=t.id WHERE (f.attr&16)!=0 {restriction}
        )"
    )
}
const PATH_JOIN: &str = " LEFT JOIN t ON t.id=f.parent";
const FULL_PATH: &str =
    "(CASE WHEN f.parent=0 THEN f.name ELSE rtrim(t.path,'\\')||'\\'||f.name END)";
const MATCHED_DIRECTORY_PATHS: &str = "
    ancestors(id) AS (
        SELECT DISTINCT parent FROM matched WHERE parent!=0
        UNION
        SELECT f.parent FROM ancestors a CROSS JOIN files f ON f.id=a.id WHERE f.parent!=0
    ),
    directories(id,parent,name) AS MATERIALIZED (
        SELECT f.id,f.parent,f.name FROM ancestors a CROSS JOIN files f ON f.id=a.id
        WHERE (f.attr&16)!=0
    ),
    t(id,path) AS MATERIALIZED (
        SELECT 0,''
        UNION ALL
        SELECT d.id,CASE WHEN d.parent=0 THEN d.name ELSE rtrim(t.path,'\\')||'\\'||d.name END
        FROM t JOIN directories d ON d.parent=t.id
    )";

pub(crate) fn order_by(sort: &str, descending: bool) -> Result<String> {
    let key = match sort {
        "" | "name" => "f.fold".into(),
        "path" => format!("{FULL_PATH} COLLATE NOCASE"),
        "size" => "f.size".into(),
        "date" => "f.mtime".into(),
        "id" => "f.id".into(),
        _ => bail!("Unknown sort column"),
    };
    let dir = if descending { "DESC" } else { "ASC" };
    Ok(format!("{key} {dir},f.id {dir}"))
}

pub fn order_results(
    db: &Connection,
    sort: &str,
    descending: bool,
    mut emit: impl FnMut(i64) -> Result<()>,
) -> Result<()> {
    let (cte, join) = if sort == "path" {
        (format!("WITH RECURSIVE {} ", directory_paths("files", "")), PATH_JOIN)
    } else {
        (String::new(), "")
    };
    let order = order_by(sort, descending)?;
    let mut stmt = db.prepare(&format!(
        "{cte}SELECT f.id FROM temp.result_ids r CROSS JOIN files f ON f.id=r.id{join} ORDER BY {order}"
    ))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        emit(row.get(0)?)?;
    }
    Ok(())
}

fn scope_directories(roots: &str) -> String {
    scope_directories_from("scope_dirs", roots, "files")
}

fn scope_directories_from(name: &str, roots: &str, source: &str) -> String {
    format!(
        "{name}(id) AS (
            SELECT id FROM {source} WHERE id IN ({roots})
            UNION
            SELECT f.id FROM {name} d JOIN {source} f ON f.parent=d.id WHERE (f.attr&16)!=0
        )"
    )
}

pub(crate) fn folder_candidates(
    db: &Connection,
    folder: &Path,
    include_folder: bool,
    mut visit: impl FnMut(i64) -> Result<()>,
) -> Result<()> {
    let roots = index::scope_roots(db, folder)?;
    if roots.is_empty() {
        return Ok(());
    }
    // These IDs come from SQLite. The parent lookup visits only the selected subtrees.
    let anchors = roots
        .iter()
        .map(|(id, _)| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let mut sql = format!(
        "WITH RECURSIVE {} SELECT id FROM files WHERE parent IN (SELECT id FROM scope_dirs)",
        scope_directories(&anchors)
    );
    let nested = roots
        .iter()
        .filter(|(_, nested)| include_folder || *nested)
        .map(|(id, _)| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    if !nested.is_empty() {
        sql.push_str(&format!(" UNION ALL SELECT id FROM files WHERE id IN ({nested})"));
    }
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        visit(row.get(0)?)?;
    }
    Ok(())
}

pub fn plan(db: &Connection, query: &str, opt: &Options, limit: Option<u64>) -> Result<Plan> {
    plan_cancellable(db, query, opt, limit, &Arc::default())
}

pub fn plan_cancellable(
    db: &Connection,
    query: &str,
    opt: &Options,
    limit: Option<u64>,
    cancel: &Arc<AtomicBool>,
) -> Result<Plan> {
    ensure!(query.len() <= 16384, "Query too long");
    let document_cache_mib = opt.document_cache_mib
        .unwrap_or(crate::config::Config::DEFAULT_DOCUMENT_CACHE_MIB);
    let tri = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='grams')",
        [],
        |r| r.get(0),
    )?;
    db.create_scalar_function("fold", 1, FunctionFlags::SQLITE_DETERMINISTIC, |c| {
        Ok(c.get_raw(0).as_str()?.to_lowercase())
    })?;
    advanced::register(db)?;
    let expr = syntax::parse(query, opt)?;
    let mut c = Compiler {
        inline_timeouts: None,
        db,
        opt,
        tri,
        args: vec![],
        path: false,
        functions: 0,
        count: None,
        cancel: cancel.clone(),
        ctes: Vec::new(),
        access: read_policy(opt),
        cloud_selector: cloud_selector(&expr, opt),
    };
    let relevance = if opt.sort == "relevance" {
        let mut terms = Vec::new();
        expr.visit_terms(false, &mut |term, inverted| terms.push((term, inverted)));
        Some(NameRelevance::new(terms, opt))
    } else {
        None
    };
    let mut cond = c.expression(&expr)?;
    let limit = match (limit, c.count) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let FileTypes {
        files,
        folders,
        extensions,
    } = FileTypes::from_filters(&opt.files)?;
    let body = match &opt.content {
        Some(ContentSearch::SelectedTypes(text)) => {
            let filter = if files {
                "1".to_owned()
            } else {
                let named = c.file_extensions(&extensions);
                if opt
                    .files
                    .iter()
                    .any(|filter| matches!(filter, FileFilter::Text))
                {
                    format!("({named}) OR ({})", c.content_text())
                } else {
                    named
                }
            };
            cond = format!("({filter}) AND ({cond})");
            let filter = if opt.regex {
                content::Filter::rg(text, opt.case, opt.word, document_cache_mib)?
            } else {
                content::Filter::new(text, opt.case, opt.word, document_cache_mib)?
            };
            Some(filter)
        }
        request => {
            if !(files && folders) {
                let filter = match (files, folders, extensions.is_empty()) {
                    (true, false, _) => "(f.attr & 16)=0".to_owned(),
                    (false, true, true) => "(f.attr & 16)!=0".to_owned(),
                    (false, true, false) => {
                        format!("((f.attr & 16)!=0 OR ({}))", c.file_extensions(&extensions))
                    }
                    _ => c.file_extensions(&extensions),
                };
                cond = format!("({filter}) AND ({cond})");
            }
            if let Some(ContentSearch::Preset(req)) = request {
                let filter = match req.scope()? {
                    content::Scope::Text => c.content_text(),
                    content::Scope::Office => c.file_extensions(content::OFFICE.split_whitespace()),
                    content::Scope::Pdf => c.file_extensions(["pdf"]),
                    content::Scope::All => "1".to_owned(),
                    content::Scope::Custom(extensions) => c.file_extensions(extensions),
                };
                cond = format!("({filter}) AND ({cond})");
                Some(req.filter(opt.case, opt.word, document_cache_mib)?)
            } else {
                None
            }
        }
    };
    let body =
        body.map(|body| body.with_access(c.access.clone().with_cloud(c.cloud_selector.is_some())));
    if body.is_some() {
        let nonbinary = c.exclude_extensions(content::BINARY.split_whitespace());
        cond = format!("(f.attr & 16)=0 AND {nonbinary} AND ({cond})");
    }
    let check_hidden_on_disk = opt.exclude_hidden && !index::has_stored_attributes(db)?;
    if opt.exclude_hidden {
        cond = format!("({cond}) AND (f.attr & 2)=0");
    }
    let mut ctes = Vec::new();
    if let Some(root) = &opt.allow_root {
        let anchors = index::scope_roots(db, &root.path)?
            .into_iter()
            .map(|(id, _)| c.arg(id))
            .collect::<Vec<_>>()
            .join(",");
        ctes.push(scope_directories_from(
            "allowed_dirs",
            &anchors,
            "main.files",
        ));
        // Limit every predicate that inspects other indexed rows, including duplicates and siblings.
        ctes.push(format!(
            "files AS (SELECT * FROM main.files WHERE id IN ({anchors}) OR parent IN (SELECT id FROM allowed_dirs))"
        ));
        ctes.push(format!(
            "allowed_parents(id) AS (
                SELECT parent FROM main.files WHERE id IN ({anchors})
                UNION
                SELECT f.parent FROM allowed_parents p CROSS JOIN main.files f ON f.id=p.id WHERE f.parent!=0
            )"
        ));
        ctes.push(directory_paths(
            "main.files",
            "AND (f.id IN (SELECT id FROM allowed_dirs) OR f.id IN (SELECT id FROM allowed_parents))",
        ));
    }
    ctes.append(&mut c.ctes);
    if opt.rg_directories {
        cond = format!("({cond}) AND f.parent IN (SELECT id FROM temp.rg_dirs)");
    } else if let Some(folder) = &opt.folder {
        let mut ids = Vec::new();
        let mut nested = Vec::new();
        for (id, include_root) in index::scope_roots(db, folder)? {
            let arg = c.arg(id);
            if include_root {
                nested.push(arg.clone());
            }
            ids.push(arg);
        }
        if ids.is_empty() {
            cond = format!("({cond}) AND 0");
        } else {
            ctes.push(scope_directories(&ids.join(",")));
            let parents = "f.parent IN (SELECT id FROM scope_dirs)";
            cond = if nested.is_empty() {
                format!("({cond}) AND {parents}")
            } else {
                format!("({cond}) AND ({parents} OR f.id IN ({}))", nested.join(","))
            };
        }
    }
    if opt.exclude_dev {
        db.create_scalar_function("dev_root", 1, FunctionFlags::SQLITE_DETERMINISTIC, |v| {
            let path = v.get_raw(0).as_str()?;
            Ok(path
                .split(['\\', '/'])
                .any(|name| DEVELOPMENT_FOLDERS.contains(&name)))
        })?;
        let indexed: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='by_dev_name')",
            [],
            |row| row.get(0),
        )?;
        let basename = index::dev_directory_condition();
        // Index roots contain full paths and use the parent index. The partial
        // index supplies the matching basenames for the remaining seed folders.
        let seeds = if indexed {
            format!(
                "SELECT id FROM files WHERE parent=0 AND (attr&16)!=0 AND dev_root(fold)
                 UNION SELECT id FROM files WHERE {basename}"
            )
        } else {
            format!(
                "SELECT id FROM files WHERE (attr&16)!=0
                 AND CASE WHEN parent=0 THEN dev_root(fold) ELSE ({basename}) END"
            )
        };
        ctes.push(format!(
            "excluded_dirs(id) AS (
                {seeds}
                UNION
                SELECT f.id FROM excluded_dirs d JOIN files f ON f.parent=d.id WHERE (f.attr&16)!=0
            )"
        ));
        cond = format!(
            "({cond}) AND CASE WHEN (f.attr&16)!=0 THEN f.id ELSE f.parent END NOT IN (SELECT id FROM excluded_dirs)"
        );
    }
    if let Some(root) = &opt.allow_root {
        let allowed = root.clone();
        let function =
            c.text_function(move |value| Ok(allowed.resolve(Path::new(value.as_str()?)).is_ok()))?;
        c.path = true;
        // Path resolution opens the file. SQLite only evaluates this arm for a match.
        cond = format!("CASE WHEN ({cond}) THEN {function}({FULL_PATH}) ELSE 0 END");
    }
    // Materialize one reconstructed path per directory. Scanning files in rowid
    // order avoids random reads and an extra full-path temporary table per file.
    let (source, cond, join) = if c.path {
        if opt.allow_root.is_none() {
            ctes.insert(0, directory_paths("files", ""));
        }
        ("files", cond, PATH_JOIN)
    } else if opt.sort == "path" {
        // Reconstruct paths only after filtering when paths are used solely for sorting.
        ctes.push(format!(
            "matched(id,parent,name,attr) AS MATERIALIZED (
                SELECT f.id,f.parent,f.name,f.attr FROM files f WHERE {cond}
            )"
        ));
        ctes.push(MATCHED_DIRECTORY_PATHS.into());
        ("matched", "1".into(), PATH_JOIN)
    } else {
        ("files", cond, "")
    };
    let cte = if ctes.is_empty() {
        String::new()
    } else {
        format!("WITH RECURSIVE {} ", ctes.join(", "))
    };
    let order = if let Some(relevance) = relevance {
        db.create_scalar_function(
            "name_relevance",
            1,
            FunctionFlags::SQLITE_DETERMINISTIC,
            move |ctx| Ok(relevance.score(ctx.get_raw(0).as_str()?)),
        )?;
        let field = if opt.case { "f.name" } else { "f.fold" };
        let direction = if opt.desc { "DESC" } else { "ASC" };
        format!(
            "name_relevance({field}) {direction},{}",
            order_by("name", opt.desc)?
        )
    } else {
        order_by(&opt.sort, opt.desc)?
    };
    let lim = limit
        .filter(|_| body.is_none() && !check_hidden_on_disk)
        .map(|n| format!(" LIMIT {}", n.min(i64::MAX as u64)))
        .unwrap_or_default();
    let (columns, names_join) = if body.is_some() {
        (
            "f.id,n.parent,n.raw,f.attr",
            " CROSS JOIN lookup_names n ON n.id=f.id",
        )
    } else {
        ("f.id", "")
    };
    Ok(Plan {
        inline_timeouts: c.inline_timeouts,
        sql: format!(
            "{cte}SELECT {columns} FROM {source} f{join}{names_join} WHERE {cond} ORDER BY {order}{lim}"
        ),
        args: c.args,
        body,
        check_hidden_on_disk,
        limit,
    })
}
pub fn stream(
    db: &Connection,
    plan: &Plan,
    cancel: Arc<AtomicBool>,
    mut emit: impl FnMut(i64) -> Result<()>,
) -> Result<(u64, Option<Span>, Span, SearchStats)> {
    stream_until_ready(db, plan, cancel, None, false, |id| {
        if let Some(id) = id {
            emit(id)?;
        }
        Ok(())
    })
}

pub(crate) fn stream_until_ready(
    db: &Connection,
    plan: &Plan,
    cancel: Arc<AtomicBool>,
    ready: Option<Box<dyn Fn() -> bool + Send>>,
    body_as_completed: bool,
    mut emit: impl FnMut(Option<i64>) -> Result<()>,
) -> Result<(u64, Option<Span>, Span, SearchStats)> {
    let order = if body_as_completed {
        BodyOrder::Preview
    } else {
        BodyOrder::Sorted
    };
    stream_results(db, plan, cancel, ready, order, None, |id, _| emit(id))
}

pub(crate) fn stream_lines(
    db: &Connection,
    plan: &Plan,
    cancel: Arc<AtomicBool>,
    limits: content::LineLimits,
    order: BodyOrder,
    accept_path: &mut dyn FnMut(&std::path::Path, u32) -> bool,
    mut emit: impl FnMut(i64, content::LineMatches) -> Result<()>,
) -> Result<SearchStats> {
    ensure!(plan.body.is_some(), "rg search requires a content pattern");
    let result = stream_results_filtered(
        db,
        plan,
        cancel,
        None,
        order,
        Some(limits),
        accept_path,
        |id, lines| {
            if let Some(id) = id {
                emit(id, lines)?;
            }
            Ok(())
        },
    )?;
    Ok(result.3)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyOrder {
    Sorted,
    Preview,    // GUI publishes early, then replays the requested order.
    Completion, // Cursor positions are immutable once sent.
}

pub(crate) fn stream_results(
    db: &Connection,
    plan: &Plan,
    cancel: Arc<AtomicBool>,
    ready: Option<Box<dyn Fn() -> bool + Send>>,
    order: BodyOrder,
    lines: Option<content::LineLimits>,
    emit: impl FnMut(Option<i64>, content::LineMatches) -> Result<()>,
) -> Result<(u64, Option<Span>, Span, SearchStats)> {
    stream_results_filtered(
        db,
        plan,
        cancel,
        ready,
        order,
        lines,
        &mut |_, _| true,
        emit,
    )
}

fn stream_results_filtered(
    db: &Connection,
    plan: &Plan,
    cancel: Arc<AtomicBool>,
    ready: Option<Box<dyn Fn() -> bool + Send>>,
    order: BodyOrder,
    lines: Option<content::LineLimits>,
    accept_path: &mut dyn FnMut(&std::path::Path, u32) -> bool,
    mut emit: impl FnMut(Option<i64>, content::LineMatches) -> Result<()>,
) -> Result<(u64, Option<Span>, Span, SearchStats)> {
    let start = Instant::now();
    let watch_cache = ready.is_some();
    let flag = cancel.clone();
    db.progress_handler(
        1024,
        Some(move || flag.load(Ordering::Relaxed) || ready.as_ref().is_some_and(|ready| ready())),
    );
    let mut n = 0;
    let mut first = None;
    let mut stats = SearchStats::default();
    let inline_before = plan
        .inline_timeouts
        .as_ref()
        .map_or(0, |n| n.load(Ordering::Relaxed));
    let update_interval = std::time::Duration::from_millis(20);
    let mut update_at = start + update_interval;
    let mut visit = |event: Option<(i64, Result<Option<content::LineMatches>>)>| -> Result<bool> {
        if cancel.load(Ordering::Relaxed) {
            bail!("Cancelled")
        }
        if order == BodyOrder::Preview {
            let now = Instant::now();
            if now >= update_at {
                emit(None, content::LineMatches::default())?;
                update_at = now + update_interval;
            }
        }
        let Some((id, matched)) = event else {
            return Ok(true);
        };
        stats.searched = true;
        let lines = match matched {
            Ok(Some(lines)) => lines,
            Ok(None) => return Ok(true),
            Err(error) if !cancel.load(Ordering::Relaxed) => {
                stats.skipped += 1;
                stats.read_error |= error.is::<std::io::Error>();
                stats.timed_out += u64::from(error.is::<content::DocumentTimeout>());
                stats.overlong += u64::from(error.is::<content::LineTooLong>());
                return Ok(true);
            }
            Err(e) => return Err(e),
        };
        if n == 0 {
            first = Some(start.elapsed());
            if watch_cache {
                let flag = cancel.clone();
                db.progress_handler(1024, Some(move || flag.load(Ordering::Relaxed)));
            }
        }
        emit(Some(id), lines)?;
        n += 1;
        Ok(plan.limit.is_none_or(|limit| n < limit))
    };
    if plan.limit != Some(0) {
        if let Some(body) = &plan.body {
            // Body searches use a dedicated reader. After its snapshot is
            // released, that connection serves results from its temp tables.
            if db.is_autocommit() {
                db.execute_batch("BEGIN")?;
            }
            let mut stmt = db.prepare(&plan.sql)?;
            body::stream(
                db,
                stmt.query(params_from_iter(&plan.args))?,
                body,
                plan.check_hidden_on_disk,
                &cancel,
                order,
                lines,
                accept_path,
                &mut visit,
            )?;
        } else {
            let mut stmt = db.prepare(&plan.sql)?;
            let mut rows = stmt.query(params_from_iter(&plan.args))?;
            while let Some(row) = rows.next()? {
                let id = row.get(0)?;
                let matched = if plan.check_hidden_on_disk {
                    use std::os::windows::fs::MetadataExt;
                    std::fs::symlink_metadata(index::path(db, id)?)
                        .map(|metadata| metadata.file_attributes() & 2 == 0)
                        .map_err(Into::into)
                } else {
                    Ok(true)
                };
                if !visit(Some((
                    id,
                    matched.map(|matched| matched.then(content::LineMatches::default)),
                )))? {
                    break;
                }
            }
        }
    }
    if let Some(counter) = &plan.inline_timeouts {
        let count = counter.load(Ordering::Relaxed) - inline_before;
        stats.skipped += count;
        stats.timed_out += count;
    }
    Ok((n, first, start.elapsed(), stats))
}

pub(crate) fn ordered_content_matches(
    db: &Connection,
    mut emit: impl FnMut(i64) -> Result<()>,
) -> Result<()> {
    let mut stmt = db.prepare("SELECT id FROM temp.content_matches ORDER BY seq")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        emit(row.get(0)?)?;
    }
    Ok(())
}
#[derive(Serialize, Clone, PartialEq, Eq)]
pub struct Hit {
    pub id: i64,
    pub name: String,
    pub path: PathBuf,
    pub directory: bool,
    pub size: Option<i64>,
    pub modified: Option<i64>,
    #[serde(skip)]
    pub native: OsString,
}
pub fn hit(db: &Connection, id: i64) -> Result<Hit> {
    hit_with_parent(db, id, |parent| index::path(db, parent))
}

pub(crate) fn page_hit(
    db: &Connection,
    id: i64,
    parents: &mut HashMap<i64, PathBuf>,
) -> Result<Hit> {
    hit_with_parent(db, id, |parent| cached_parent(db, parents, parent))
}

pub(crate) fn page_path(
    db: &Connection,
    id: i64,
    parents: &mut HashMap<i64, PathBuf>,
) -> Result<PathBuf> {
    let (parent, name) = {
        let mut stmt = db.prepare_cached("SELECT parent,raw FROM lookup_names WHERE id=?")?;
        let mut rows = stmt.query([id])?;
        let row = rows.next()?.context("File no longer in the index")?;
        (row.get(0)?, index::unpack(row.get_ref(1)?.as_blob()?)?)
    };
    path_with_parent(parent, name, |parent| cached_parent(db, parents, parent))
}

fn cached_parent(db: &Connection, parents: &mut HashMap<i64, PathBuf>, parent: i64) -> Result<PathBuf> {
    Ok(match parents.entry(parent) {
        Entry::Occupied(path) => path.get().clone(),
        Entry::Vacant(path) => path.insert(index::path(db, parent)?).clone(),
    })
}

fn path_with_parent(
    parent: i64,
    name: OsString,
    parent_path: impl FnOnce(i64) -> Result<PathBuf>,
) -> Result<PathBuf> {
    if parent == 0 {
        return Ok(name.into());
    }
    index::validate_component(&name)?;
    let mut path = parent_path(parent)?;
    path.push(name);
    Ok(path)
}

fn hit_with_parent(
    db: &Connection,
    id: i64,
    parent_path: impl FnOnce(i64) -> Result<PathBuf>,
) -> Result<Hit> {
    let mut st = db.prepare_cached(
        "SELECT f.name,f.attr,f.size,f.mtime,n.parent,n.raw
         FROM files f JOIN lookup_names n ON n.id=f.id WHERE f.id=?",
    )?;
    let mut rows = st.query([id])?;
    let r = rows.next()?.context("File no longer in the index")?;
    let parent: i64 = r.get(4)?;
    let name = index::unpack(r.get_ref(5)?.as_blob()?)?;
    let path = path_with_parent(parent, name, parent_path)?;
    let native = path.as_os_str().to_owned();
    Ok(Hit {
        id,
        name: r.get(0)?,
        path,
        directory: r.get::<_, u32>(1)? & 16 != 0,
        size: r.get(2)?,
        modified: r.get(3)?,
        native,
    })
}

impl Hit {
    pub(crate) fn json_with_matches(
        &self,
        matches: Option<content::LineMatches>,
    ) -> serde_json::Value {
        let mut obj = self.json();
        if let Some(matches) = matches {
            obj["matches"] = serde_json::json!(matches.lines);
            obj["matches_truncated"] = serde_json::json!(matches.truncated);
        }
        obj
    }

    pub fn json(&self) -> serde_json::Value {
        use std::os::windows::ffi::OsStrExt;
        let mut obj = serde_json::json!({"id":self.id,"name":self.name,"path":self.path.to_string_lossy(),"directory":self.directory,"size":self.size,"modified":self.modified});
        if self.path.to_str().is_none() {
            obj["path_utf16"] = serde_json::json!(self.native.encode_wide().collect::<Vec<_>>());
        }
        obj
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, path::Path};

    #[test]
    fn timed_out_document_is_counted_and_the_next_file_still_matches() {
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open_in_memory().unwrap();
        index::schema(&db).unwrap();
        index::finish(&db, false).unwrap();
        let root = index::put(&db, 0, dir.path().as_os_str(), 16, None, None, None).unwrap();
        for name in ["a.pdf", "b.txt"] {
            index::put(&db, root, OsStr::new(name), 0, None, None, None).unwrap();
            std::fs::write(dir.path().join(name), "needle").unwrap();
        }
        let opt = Options {
            content: Some(ContentSearch::Preset(content::Request {
                text: "needle".into(),
                types: "all".into(),
                ..Default::default()
            })),
            document_cache_mib: Some(0),
            sort: "name".into(),
            ..Default::default()
        };
        let mut plan = plan(&db, "", &opt, None).unwrap();
        let mut policy = read_policy(&opt);
        policy.document_timeout = Span::ZERO;
        plan.body = plan.body.take().map(|filter| filter.with_access(policy));
        let (n, _, _, stats) = stream(&db, &plan, Default::default(), |id| {
            assert_eq!(hit(&db, id)?.name, "b.txt");
            Ok(())
        })
        .unwrap();
        assert_eq!((n, stats.skipped, stats.timed_out), (1, 1, 1));
    }

    #[test]
    fn preload_replaces_sql_only_before_its_first_result() {
        let db = Connection::open_in_memory().unwrap();
        let plan = Plan {
            inline_timeouts: None,
            sql:
                "WITH RECURSIVE ids(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM ids WHERE id<4000)
                  SELECT id FROM ids"
                    .into(),
            args: vec![],
            body: None,
            check_hidden_on_disk: false,
            limit: None,
        };
        let ready = Arc::new(AtomicBool::new(false));
        let check = ready.clone();
        let (count, _, _, _) = stream_until_ready(
            &db,
            &plan,
            Default::default(),
            Some(Box::new(move || check.load(Ordering::Relaxed))),
            false,
            |_| {
                ready.store(true, Ordering::Relaxed);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(count, 4000);

        let mut sorted = plan;
        sorted.sql.push_str(" ORDER BY id DESC");
        let error = stream_until_ready(
            &db,
            &sorted,
            Default::default(),
            Some(Box::new(|| true)),
            false,
            |_| panic!("The preload should interrupt SQLite before it emits the first row"),
        )
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .unwrap()
                .sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
    }

    #[test]
    fn folder_search_matches_indexed_descendants_and_nested_roots() {
        let db = Connection::open_in_memory().unwrap();
        index::schema(&db).unwrap();
        index::finish(&db, true).unwrap();
        let add = |parent, name, attr| {
            index::put(&db, parent, OsStr::new(name), attr, None, None, None).unwrap()
        };
        let root = add(0, r"C:\Work", 16);
        let project = add(root, "Équipe", 16);
        let sub = add(project, "sub", 16);
        let direct = add(project, "in.txt", 0);
        let nested = add(sub, "nested.txt", 0);
        let sibling = add(root, "Équipe-old", 16);
        add(sibling, "outside.txt", 0);
        let independent = add(0, r"C:\Other\Indexed", 16);
        let other = add(independent, "other.txt", 0);

        let results = |folder: &str, query: &str, sort: &str| {
            let opt = Options {
                folder: Some(Path::new(folder).to_owned()),
                sort: sort.into(),
                ..Default::default()
            };
            let plan = plan(&db, query, &opt, None).unwrap();
            let mut matches = Vec::new();
            stream(&db, &plan, Default::default(), |id| {
                matches.push(id);
                Ok(())
            })
            .unwrap();
            matches
        };

        assert_eq!(
            results(r"\\?\C:\work\équipe\", "ext:txt", "path"),
            [direct, nested]
        );
        assert_eq!(results(r"C:\Work\Équipe", "", "id"), [sub, direct, nested]);
        assert!(results(r"C:\Work\Unindexed", "ext:txt", "id").is_empty());
        assert_eq!(results(r"C:\Other", "", "id"), [independent, other]);
        assert_eq!(results(r"C:\Other\Indexed", "", "id"), [other]);
    }
}
