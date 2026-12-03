mod encoding;
mod office;
mod pdf;
use anyhow::{Result, ensure};
use regex::bytes::{Regex, RegexBuilder};
use std::{fs::File, path::Path, sync::atomic::AtomicBool};
pub const TEXT: &str = "txt md markdown log json jsonl toml yaml yml csv tsv xml html htm css ini cfg conf env rs py js jsx ts tsx c cpp h hpp cs java kt kts go rb php sh bat ps1 sql tex srt";
pub const OFFICE: &str = "doc docx docm ppt pptx pptm xls xlsx xlsm hwp hwpx odt ods odp";

pub fn supported_extensions() -> impl Iterator<Item = &'static str> {
    TEXT.split_whitespace()
        .chain(OFFICE.split_whitespace())
        .chain(["pdf"])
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
}
impl Request {
    pub fn file_extensions(&self) -> Result<Vec<String>> {
        let list = match self.types.as_str() {
            "" | "text" => TEXT,
            "office" => OFFICE,
            "pdf" => "pdf",
            "all" => return Ok(supported_extensions().map(str::to_owned).collect()),
            "custom" => return parse_extensions(&self.extensions),
            _ => anyhow::bail!("Unknown file type preset"),
        };
        Ok(list.split_whitespace().map(str::to_owned).collect())
    }
}
pub struct Filter {
    matcher: Regex,
    context: usize,
}
impl Filter {
    pub fn new(text: &str, sensitive: bool, word: bool) -> Result<Self> {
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
        Ok(Self {
            matcher: RegexBuilder::new(&pattern)
                .case_insensitive(!sensitive)
                .build()?,
            context: text.len() * 4 + 12,
        })
    }
    pub fn matches(&self, p: &Path, cancel: &AtomicBool) -> Result<bool> {
        let m = std::fs::symlink_metadata(p)?;
        ensure!(
            m.is_file() && std::os::windows::fs::MetadataExt::file_attributes(&m) & 0x400 == 0,
            "Unavailable file"
        );
        let file = File::open(p)?;
        let ext = p
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        if ext == "pdf" {
            return pdf::matches(file, cancel, |s| self.matcher.is_match(s.as_bytes()));
        }
        if OFFICE.split_whitespace().any(|e| e == ext) {
            return office::matches(file, &ext, cancel, |s| self.matcher.is_match(s.as_bytes()));
        }
        let mut tail = Vec::new();
        encoding::scan(file, cancel, |bytes, eof| {
            tail.extend_from_slice(bytes);
            // At least one complete following scalar disambiguates a word boundary at a read boundary.
            let valid = self
                .matcher
                .find_iter(&tail)
                .any(|m| eof || m.end() + 4 <= tail.len());
            if !valid && tail.len() > self.context {
                let start = tail.len() - self.context;
                tail.copy_within(start.., 0);
                tail.truncate(self.context);
            }
            valid
        })
    }
}
