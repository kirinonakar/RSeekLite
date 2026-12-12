//! Compile the subset of the search language supported by the filename cache.
use super::Names;
use crate::search::{self, FileTypes, Options};
use anyhow::{Result, ensure};

pub(crate) struct Query {
    pub(super) groups: Vec<Vec<Term>>,
    pub(super) narrow: Option<String>,
    pub(super) types: FileTypes,
    pub(super) relevance: Option<search::NameRelevance>,
    pub date_anchor: Option<chrono::NaiveDate>,
}

pub(super) struct Term {
    pub(super) invert: bool,
    pub(super) directory: Option<bool>,
    pub(super) extensions: Option<Vec<String>>,
    pub(super) path: bool,
    pub(super) test: Test,
}

pub(super) enum Test {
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

pub(super) enum Pattern {
    Literal(String),
    Regex {
        regex: regex::Regex,
        edge: Option<String>,
        interior: Option<String>,
    },
}

impl Names {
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
}

impl Query {
    pub(super) fn prepare_paths(&self, names: &Names, options: &Options) -> bool {
        for term in self.groups.iter().flatten() {
            match &term.test {
                Test::Drive(drive) if ascii_drive(drive).is_none() => {
                    if !names.prepare_prefixes() {
                        return false;
                    }
                }
                Test::Text(pattern) if term.path => {
                    if !names.prepare_prefixes() {
                        return false;
                    }
                    if options.case || matches!(pattern, Pattern::Regex { .. }) {
                        names.prepare_original_prefixes();
                    }
                }
                _ => {}
            }
        }
        true
    }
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
            Pattern::Regex {
                regex,
                edge,
                interior,
            }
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

pub(super) fn ascii_drive(drive: &str) -> Option<u32> {
    let pair: [u8; 2] = drive.as_bytes().try_into().ok()?;
    pair.is_ascii().then(|| u16::from_le_bytes(pair).into())
}

pub(super) fn regex_prefilters(
    regex: &regex::Regex,
    case: bool,
) -> (Option<String>, Option<String>) {
    use regex_syntax::hir::literal::{ExtractKind, Extractor};
    use regex_syntax::hir::{Class, HirKind};
    let Ok(hir) = regex_syntax::ParserBuilder::new()
        .case_insensitive(!case)
        .build()
        .parse(regex.as_str())
    else {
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
                    run.extend(
                        literal
                            .0
                            .iter()
                            .map(|byte| byte.to_ascii_lowercase() as char),
                    );
                    continue;
                }
                HirKind::Class(Class::Unicode(class)) => {
                    let ranges = class.ranges();
                    if let Some(first) = ranges.first() {
                        let folded = first.start().to_ascii_lowercase();
                        if folded.is_ascii()
                            && ranges.iter().all(|range| {
                                range.start() == range.end()
                                    && range.start().to_ascii_lowercase() == folded
                            })
                        {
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
