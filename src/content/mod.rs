mod cache;
mod encoding;
mod office;
mod pdf;
mod worker;
use anyhow::{Result, ensure};
use regex::bytes::{Regex, RegexBuilder};
use std::{
    fs::File,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
pub const TEXT: &str = "txt md markdown log json jsonl toml yaml yml csv tsv xml html htm css ini cfg conf env rs py js jsx ts tsx c cpp h hpp cs java kt kts go rb php sh bat ps1 sql tex srt";
pub const OFFICE: &str = "doc docx docm ppt pptx pptm xls xlsx xlsm hwp hwpx odt ods odp rtf";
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
}
pub enum Scope {
    Text,
    Office,
    Pdf,
    All,
    Custom(Vec<String>),
}
pub(crate) struct Cancellation<'a> {
    pub request: &'a AtomicBool,
    pub finished: &'a AtomicBool,
}

impl Cancellation<'_> {
    pub fn check(&self) -> Result<()> {
        ensure!(
            !self.request.load(Ordering::Relaxed) && !self.finished.load(Ordering::Relaxed),
            "Cancelled"
        );
        Ok(())
    }
}

pub struct Filter {
    matcher: Regex,
    context: usize,
    cache_mib: u32,
}

pub(crate) struct Scanner {
    filter: Filter,
    cache: Option<Option<cache::Cache>>,
    read_buffers: encoding::Buffers,
}

impl Filter {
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
    pub(crate) fn from_pattern(
        pattern: &str,
        sensitive: bool,
        context: usize,
        cache_mib: u32,
    ) -> Result<Self> {
        Ok(Self {
            matcher: RegexBuilder::new(pattern)
                .case_insensitive(!sensitive)
                .size_limit(4 << 20)
                .build()?,
            context,
            cache_mib,
        })
    }
    pub fn scanner(&self) -> Scanner {
        Scanner {
            filter: Self {
                matcher: self.matcher.clone(),
                context: self.context,
                cache_mib: self.cache_mib,
            },
            cache: None,
            read_buffers: encoding::Buffers::default(),
        }
    }
}

impl Scanner {
    pub fn matches(
        &mut self,
        p: &Path,
        exclude_hidden: bool,
        cancel: &Cancellation<'_>,
    ) -> Result<bool> {
        cancel.check()?;
        let ext = p
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        if has_extension(BINARY, &ext) {
            return Ok(false);
        }
        let m = std::fs::symlink_metadata(p)?;
        let attributes = m.file_attributes();
        if exclude_hidden && attributes & 2 != 0 {
            return Ok(false);
        }
        ensure!(m.is_file() && attributes & 0x400 == 0, "Unavailable file");
        let document = ext == "pdf" || has_extension(OFFICE, &ext);
        let mut file = File::open(p)?;
        let size = if document {
            file.metadata()?.len()
        } else {
            m.len()
        };
        let isolated = document && worker::isolates(&ext, size);
        if isolated && ext == "pdf" {
            // Keep the length and contents stable while the worker maps the file.
            file = File::options()
                .read(true)
                .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
                .open(p)?;
        }
        let matcher = &self.filter.matcher;
        if document {
            let scan = |visit: &mut dyn FnMut(&str) -> bool| {
                if isolated {
                    worker::matches(&file, &ext, cancel, visit)
                } else if ext == "pdf" {
                    pdf::matches(&file, cancel, visit)
                } else {
                    office::matches(&file, &ext, cancel, visit)
                }
            };
            let mut visit = |s: &str| matcher.is_match(s.as_bytes());
            let Some(cache) = self
                .cache
                .get_or_insert_with(|| {
                    (self.filter.cache_mib > 0)
                        .then(|| cache::Cache::open(self.filter.cache_mib).ok())
                        .flatten()
                })
                .as_mut()
            else {
                return scan(&mut visit);
            };
            let Some(stamp) = cache::file_stamp(&file) else {
                return scan(&mut visit);
            };
            let key = crate::index::raw(p.as_os_str());
            if let Ok(Some(matched)) =
                cache.lookup(&key, &stamp, cancel, |text| matcher.is_match(text))
            {
                return Ok(matched);
            }
            let mut matched = false;
            let mut first_match = None;
            let mut body = Some(Vec::new());
            let result = scan(&mut |s| {
                matched = matched || visit(s);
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
                let _ = cache.save(&key, &stamp, &body);
            }
            return if matched { Ok(true) } else { result };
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

pub fn run_worker(ext: &str) -> Result<()> {
    worker::run(ext)
}
