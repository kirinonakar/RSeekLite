use super::{Options, initial_index};
use anyhow::{Context, Result, bail, ensure};

pub(super) enum Expr {
    Term(String),
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

#[derive(PartialEq)]
enum Token {
    Term(String),
    Not,
    And,
    Pipe,
    Or,
    Open,
    Close,
    Apply(String),
}

fn tokens(query: &str) -> Result<Vec<Token>> {
    let mut output = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut has_quotes = false;
    let mut literal = false;
    let mut chars = query.char_indices().peekable();
    let flush =
        |output: &mut Vec<Token>, word: &mut String, has_quotes: &mut bool, literal: &mut bool| {
            if !word.is_empty() || *has_quotes {
                let mut value = std::mem::take(word);
                let token = if *literal && key(&value).is_some() {
                    value.insert_str(0, "name:");
                    Token::Term(value)
                } else if !*has_quotes && value.eq_ignore_ascii_case("or") {
                    Token::Or
                } else if !*has_quotes && value.eq_ignore_ascii_case("and") {
                    Token::And
                } else if !*has_quotes && value.eq_ignore_ascii_case("not") {
                    Token::Not
                } else {
                    Token::Term(value)
                };
                output.push(token);
            }
            *has_quotes = false;
            *literal = false;
        };
    while let Some((offset, ch)) = chars.next() {
        if ch == '"' {
            literal |= word.is_empty() && !has_quotes;
            has_quotes = true;
            quoted = !quoted;
            continue;
        }
        if quoted {
            word.push(ch);
            continue;
        }
        if ch == ':'
            && !literal
            && word.ends_with('*')
            && word.contains(|c: char| c.is_ascii_alphabetic())
            && !word.contains(['\\', '/'])
        {
            word.pop();
            word.push(':');
            word.push_str(&query[offset + 1..]);
            break;
        }
        let comparison = word.contains(':')
            && word.ends_with([':', ';'])
            && chars.peek().is_some_and(|(_, next)| !next.is_whitespace());
        if ch == '<' && !literal && word.ends_with(':') && takes_group(&word) {
            output.push(Token::Apply(std::mem::take(&mut word)));
            has_quotes = false;
            continue;
        }
        let regex = !literal
            && word
                .split(':')
                .take_while(|part| {
                    part.bytes()
                        .all(|byte| byte.is_ascii_alphabetic() || byte == b'-')
                })
                .any(|part| part.eq_ignore_ascii_case("regex"));
        let regex_angle = regex
            && (word.ends_with('\\')
                || word
                    .rsplit_once('[')
                    .is_some_and(|(_, class)| !class.contains(']'))
                || ch == '<' && word.ends_with("(?")
                || ch == '>'
                    && word
                        .rsplit_once("(?<")
                        .is_some_and(|(_, group)| !group.contains('>')));
        let operator = match ch {
            '|' if !regex => Some(Token::Pipe),
            '!' if word.is_empty() && !has_quotes => Some(Token::Not),
            '<' if !comparison && !regex_angle => Some(Token::Open),
            '>' if !comparison && !regex_angle => Some(Token::Close),
            _ => None,
        };
        if ch.is_whitespace() || operator.is_some() {
            flush(&mut output, &mut word, &mut has_quotes, &mut literal);
            output.extend(operator);
        } else {
            word.push(ch);
        }
    }
    ensure!(!quoted, "Unclosed quote");
    flush(&mut output, &mut word, &mut has_quotes, &mut literal);
    ensure!(output.len() <= 128, "Too many search terms");
    Ok(output)
}

fn takes_group(value: &str) -> bool {
    let Some(function) = value.trim_end_matches(':').rsplit(':').next() else {
        return false;
    };
    matches!(
        local_key(function).as_str(),
        "case"
            | "nocase"
            | "file"
            | "folder"
            | "path"
            | "nopath"
            | "name"
            | "whole"
            | "ww"
            | "startwith"
            | "endwith"
            | "ext"
            | "extension"
            | "stem"
            | "content"
            | "parent"
            | "ancestor"
            | "child"
            | "childfile"
            | "childfolder"
            | "descendant"
            | "sibling"
            | "title"
            | "artist"
    )
}

pub(crate) fn key(value: &str) -> Option<(&str, &str)> {
    let (key, argument) = value.split_once(':')?;
    // A drive prefix and a colon within a path are filename text.
    (key.len() > 1
        && key
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'-'))
    .then_some((key, argument))
}

pub(crate) fn local_key(key: &str) -> String {
    match key.to_ascii_lowercase().replace('-', "").as_str() {
        "datemodified" => "dm".into(),
        "datecreated" => "dc".into(),
        "dateaccessed" => "da".into(),
        "infolder" | "nosubfolders" => "parent".into(),
        "filesonly" | "fileonly" | "files" => "file".into(),
        "foldersonly" | "folderonly" | "folders" => "folder".into(),
        "filename" => "name".into(),
        "fullpath" => "path".into(),
        "attr" | "attrib" | "attribute" | "attributes" => "attributes".into(),
        other => other.into(),
    }
}

pub(super) fn parse(query: &str, options: &Options) -> Result<Expr> {
    ensure!(query.len() <= 16384, "Query too long");
    if options.regex && !query.is_empty() {
        return Ok(Expr::Term(query.into()));
    }
    let tokens = tokens(query)?;
    if tokens.is_empty() {
        return Ok(Expr::And(Vec::new()));
    }
    let mut parser = Parser {
        tokens: tokens.into_iter().peekable(),
    };
    let expr = parser.or()?;
    ensure!(
        parser.tokens.peek().is_none(),
        "Unexpected closing search group"
    );
    Ok(expr)
}

struct Parser {
    tokens: std::iter::Peekable<std::vec::IntoIter<Token>>,
}

impl Parser {
    // Keep the existing textual OR precedence. Everything's | groups tighter
    // than whitespace, even when the pipe is surrounded by spaces.
    fn or(&mut self) -> Result<Expr> {
        let mut terms = vec![self.and()?];
        while self.tokens.next_if_eq(&Token::Or).is_some() {
            terms.push(self.and()?);
        }
        Ok(join(terms, Expr::Or))
    }

    fn and(&mut self) -> Result<Expr> {
        let mut terms = vec![self.pipe()?];
        while matches!(
            self.tokens.peek(),
            Some(Token::Term(_) | Token::Open | Token::Apply(_) | Token::Not | Token::And)
        ) {
            self.tokens.next_if_eq(&Token::And);
            terms.push(self.pipe()?);
        }
        Ok(join(terms, Expr::And))
    }

    fn pipe(&mut self) -> Result<Expr> {
        let mut terms = vec![self.atom()?];
        while self.tokens.next_if_eq(&Token::Pipe).is_some() {
            terms.push(self.atom()?);
        }
        Ok(join(terms, Expr::Or))
    }

    fn atom(&mut self) -> Result<Expr> {
        match self.tokens.next() {
            Some(Token::Term(mut term)) => {
                if !term.is_empty() && term.chars().all(|c| initial_index(c).is_some()) {
                    term.insert_str(0, "initial:");
                }
                Ok(Expr::Term(term))
            }
            Some(Token::Not) => Ok(Expr::Not(Box::new(self.atom()?))),
            Some(token @ (Token::Open | Token::Apply(_))) => {
                let mut expr = self.or()?;
                self.tokens
                    .next_if_eq(&Token::Close)
                    .context("Unclosed search group")?;
                if let Token::Apply(prefix) = token {
                    expr.prefix_terms(&prefix);
                }
                Ok(expr)
            }
            _ => bail!("Missing search operand"),
        }
    }
}

fn join(mut terms: Vec<Expr>, group: impl FnOnce(Vec<Expr>) -> Expr) -> Expr {
    if terms.len() == 1 {
        terms.pop().unwrap()
    } else {
        group(terms)
    }
}

impl Expr {
    fn prefix_terms(&mut self, prefix: &str) {
        match self {
            Self::Term(term) => term.insert_str(0, prefix),
            Self::Not(expr) => expr.prefix_terms(prefix),
            Self::And(terms) | Self::Or(terms) => {
                for term in terms {
                    term.prefix_terms(prefix);
                }
            }
        }
    }

    pub(super) fn visit_terms<'a>(&'a self, inverted: bool, visit: &mut impl FnMut(&'a str, bool)) {
        match self {
            Self::Term(term) => visit(term, inverted),
            Self::Not(expr) => expr.visit_terms(!inverted, visit),
            Self::And(expressions) | Self::Or(expressions) => {
                for expr in expressions {
                    expr.visit_terms(inverted, visit);
                }
            }
        }
    }

    pub(super) fn clauses(&self, inverted: bool) -> Option<Vec<Vec<(String, bool)>>> {
        // Keep the saved index's fast, flat predicate for small Boolean queries.
        // SQLite evaluates the expression directly if expansion would be costly.
        const MAX_CLAUSES: usize = 32;
        match self {
            Self::Term(term) => Some(vec![vec![(term.clone(), inverted)]]),
            Self::Not(expr) => expr.clauses(!inverted),
            Self::And(terms) | Self::Or(terms) => {
                let all = matches!(self, Self::And(_)) != inverted;
                let mut result = if all { vec![Vec::new()] } else { Vec::new() };
                for term in terms {
                    let mut part = term.clauses(inverted)?;
                    if all {
                        if result.len() * part.len() > MAX_CLAUSES {
                            return None;
                        }
                        if result.len() == 1 && part.len() == 1 {
                            result[0].append(&mut part[0]);
                            continue;
                        }
                        result = result
                            .into_iter()
                            .flat_map(|group| {
                                part.iter().map(move |extra| {
                                    let mut joined = group.clone();
                                    joined.extend_from_slice(extra);
                                    joined
                                })
                            })
                            .collect();
                    } else {
                        result.extend(part);
                        if result.len() > MAX_CLAUSES {
                            return None;
                        }
                    }
                }
                Some(result)
            }
        }
    }
}
