use super::{Options, query_key, query_key_name, unescape_pasted_filename_regex};
use anyhow::{Context, Result, ensure};
use regex::{Regex, RegexBuilder};

#[derive(Clone, Copy)]
pub(super) struct Mode {
    pub(super) case: bool,
    pub(super) word: bool,
    pub(super) regex: bool,
    pub(super) path: Option<bool>,
    pub(super) directory: Option<bool>,
    whole: bool,
    start: bool,
    end: bool,
    prefix: bool,
    suffix: bool,
    wildcard: Wildcard,
    dot_all: bool,
    multiline: bool,
    ungreedy: bool,
    strip_marks: bool,
    strip_space: bool,
    strip_punctuation: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wildcard {
    Basic,
    Extended,
    Disabled,
}

impl Mode {
    pub(super) fn from_options(options: &Options) -> Self {
        Self {
            case: options.case,
            word: options.word && !options.regex,
            regex: options.regex,
            path: options.path.then_some(true),
            directory: None,
            whole: false,
            start: false,
            end: false,
            prefix: false,
            suffix: false,
            wildcard: Wildcard::Basic,
            dot_all: false,
            multiline: false,
            ungreedy: false,
            strip_marks: false,
            strip_space: false,
            strip_punctuation: false,
        }
    }

    pub(super) fn modifiers<'a>(&mut self, mut value: &'a str) -> &'a str {
        while let Some((key, argument)) = query_key(value) {
            match query_key_name(key).as_str() {
                "case" => self.case = true,
                "nocase" => self.case = false,
                "path" => self.path = Some(true),
                "nopath" => self.path = Some(false),
                "file" => self.directory = Some(false),
                "folder" => self.directory = Some(true),
                "nofileonly" | "nofolderonly" => self.directory = None,
                "whole" | "wholefilename" | "wfn" | "entire" => self.whole = true,
                "nowholefilename" | "nowfn" => self.whole = false,
                "wholeword" | "wholewords" | "ww" => self.word = true,
                "nowholeword" | "nowholewords" | "noww" => self.word = false,
                "startwith" | "startswith" => self.start = true,
                "endwith" | "endswith" => self.end = true,
                "prefix" => self.prefix = true,
                "noprefix" => self.prefix = false,
                "suffix" => self.suffix = true,
                "nosuffix" => self.suffix = false,
                "regex" => self.regex = true,
                "noregex" => self.regex = false,
                "wildcards" => self.wildcard = Wildcard::Extended,
                "nowildcards" => self.wildcard = Wildcard::Disabled,
                "diacritics" => self.strip_marks = false,
                "nodiacritics" => self.strip_marks = true,
                "ignorewhitespace" | "nows" => self.strip_space = true,
                "noignorewhitespace" => self.strip_space = false,
                "ignorepunctuation" | "nopunc" => self.strip_punctuation = true,
                "noignorepunctuation" => self.strip_punctuation = false,
                "dotall" => self.dot_all = true,
                "nodotall" => self.dot_all = false,
                "multiline" => self.multiline = true,
                "nomultiline" => self.multiline = false,
                "ungreedy" => self.ungreedy = true,
                "noungreedy" => self.ungreedy = false,
                _ => break,
            }
            value = argument;
        }
        value
    }

    pub(super) fn simple(self) -> bool {
        !self.regex
            && !self.word
            && !self.whole
            && !self.start
            && !self.end
            && !self.prefix
            && !self.suffix
            && self.wildcard == Wildcard::Basic
            && !self.normalizes()
    }

    pub(super) fn normalizes(self) -> bool {
        self.strip_marks || self.strip_space || self.strip_punctuation
    }

    pub(super) fn normalize(self, value: &str) -> String {
        use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
        let chars: Box<dyn Iterator<Item = char>> = if self.strip_marks {
            Box::new(value.nfd().filter(|ch| !is_combining_mark(*ch)))
        } else {
            Box::new(value.chars())
        };
        chars
            .filter(|ch| {
                !(self.strip_space && ch.is_whitespace()
                    || self.strip_punctuation && punctuation(*ch))
            })
            .collect()
    }

    pub(super) fn exact(mut self) -> Self {
        self.whole = true;
        self
    }

    pub(super) fn pattern(self, value: &str, path: bool) -> Result<Regex> {
        let normalized;
        let value = if self.normalizes() && !self.regex {
            normalized = self.normalize(value);
            normalized.as_str()
        } else {
            value
        };
        let is_glob = !self.regex
            && (self.wildcard == Wildcard::Extended
                || self.wildcard == Wildcard::Basic && value.contains(['*', '?']));
        let mut pattern = if self.regex {
            (!path)
                .then(|| unescape_pasted_filename_regex(value))
                .flatten()
                .unwrap_or_else(|| value.to_owned())
        } else if is_glob {
            glob(value, self.wildcard == Wildcard::Extended)?
        } else {
            regex::escape(value)
        };
        if self.whole
            || is_glob
            || self.start
            || self.end
            || self.word
            || self.prefix
            || self.suffix
        {
            let start = if self.whole || is_glob || self.start {
                r"\A"
            } else if self.word || self.prefix {
                r"\b"
            } else {
                ""
            };
            let end = if self.whole || is_glob || self.end {
                r"\z"
            } else if self.word || self.suffix {
                r"\b"
            } else {
                ""
            };
            pattern = format!("{start}(?:{pattern}){end}");
        }
        let mut flags = String::new();
        if !self.case {
            flags.push('i');
        }
        if self.dot_all || is_glob {
            flags.push('s');
        }
        if self.multiline {
            flags.push('m');
        }
        if self.ungreedy {
            flags.push('U');
        }
        if !flags.is_empty() {
            pattern = format!("(?{flags}:{pattern})");
        }
        Ok(RegexBuilder::new(&pattern).size_limit(4 << 20).build()?)
    }
}

fn punctuation(ch: char) -> bool {
    static PATTERN: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\p{P}").unwrap());
    ch.is_ascii_punctuation() || !ch.is_ascii() && PATTERN.is_match(ch.encode_utf8(&mut [0; 4]))
}

fn glob(value: &str, extended: bool) -> Result<String> {
    let mut pattern = String::new();
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            '#' if extended => pattern.push_str("[0-9]"),
            '[' if extended => {
                let mut class = String::from("[");
                if chars.next_if_eq(&'!').is_some() {
                    class.push('^');
                }
                let mut closed = false;
                for ch in chars.by_ref() {
                    if ch == ']' {
                        closed = true;
                        break;
                    }
                    if matches!(ch, '[' | '\\' | '^' | '&' | '~') {
                        class.push('\\');
                    }
                    class.push(ch);
                }
                ensure!(closed, "Unclosed wildcard character set");
                class.push(']');
                pattern.push_str(&class);
            }
            '\\' if extended => {
                let escaped = chars.next().context("Unfinished wildcard escape")?;
                let escaped = match escaped {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'x' => {
                        let hex: String = chars.by_ref().take(2).collect();
                        ensure!(hex.len() == 2, "Expected two hexadecimal digits");
                        char::from(u8::from_str_radix(&hex, 16)?)
                    }
                    escaped => escaped,
                };
                regex_syntax::escape_into(escaped.encode_utf8(&mut [0; 4]), &mut pattern);
            }
            ch => regex_syntax::escape_into(ch.encode_utf8(&mut [0; 4]), &mut pattern),
        }
    }
    Ok(pattern)
}
