use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
};

pub const DEVELOPMENT_FOLDERS: &[&str] = &[
    "venv",
    ".venv",
    "node_modules",
    ".git",
    "dist",
    "obj",
    "bin",
    "build",
    "target",
    "__pycache__",
    ".next",
    ".nuxt",
    ".gradle",
    ".vs",
];
pub const TRAY_RELEASE_SECONDS: u32 = 10;
// Increment the filename version when document extraction or cache encoding changes.
pub(crate) const DOCUMENT_CACHE_FILE: &str = "document-text-v1.db";

pub(crate) fn enable_compression(file: &std::fs::File) {
    use std::{os::windows::io::AsRawHandle, ptr::null_mut};
    use windows_sys::Win32::{
        Storage::FileSystem::COMPRESSION_FORMAT_DEFAULT,
        System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_COMPRESSION},
    };

    let format = COMPRESSION_FORMAT_DEFAULT;
    let mut returned = 0;
    // The handle and buffers remain valid for this synchronous call.
    unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_COMPRESSION,
            (&format as *const u16).cast(),
            size_of::<u16>() as u32,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        );
    }
}

pub const TEMP_PREFIX: &str = ".rseeklite-tmp-";
pub const TEMP_RANDOM_LEN: usize = 6;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SavedFilter {
    Query(String),
    Preset(SearchPreset),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchPreset {
    pub query: String,
    pub folder: Option<SavedFolder>,
    pub body_enabled: bool,
    pub body_query: String,
    pub exclude_dev: bool,
    pub exclude_hidden: bool,
    pub files: bool,
    pub folders: bool,
    pub text: bool,
    pub office: bool,
    pub pdf: bool,
    pub custom: bool,
    pub extensions: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub full_path: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SavedFolder {
    Text(String),
    Utf16(Vec<u16>),
}

impl From<&Path> for SavedFolder {
    fn from(path: &Path) -> Self {
        match path.to_str() {
            Some(s) => Self::Text(s.to_owned()),
            None => Self::Utf16(path.as_os_str().encode_wide().collect()),
        }
    }
}

impl From<&SavedFolder> for PathBuf {
    fn from(folder: &SavedFolder) -> Self {
        match folder {
            SavedFolder::Text(path) => Self::from(path),
            SavedFolder::Utf16(path) => Self::from(OsString::from_wide(path)),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Config {
    #[serde(skip)]
    pub app_home: PathBuf,
    #[serde(skip)]
    pub index_store: PathBuf,
    pub all_drives: bool,
    pub excluded_drives: Vec<PathBuf>,
    #[serde(skip)]
    pub targets: Vec<PathBuf>,
    pub roots: Vec<PathBuf>,
    pub exclude: Vec<PathBuf>,
    pub excluded_folder_names: Vec<String>,
    pub excluded_names: Vec<String>,
    pub index_dir: Option<PathBuf>,
    pub language: String,
    pub theme: String,
    pub font_family: String,
    pub renderer: String,
    pub mode: String,
    pub hotkey: String,
    pub autostart: bool,
    pub start_hidden: bool,
    pub close_to_tray: bool,
    pub escape_to_tray: bool,
    pub topmost: bool,
    #[serde(rename = "substring_index")]
    pub trigram: bool,
    pub sizes: bool,
    pub modified: bool,
    pub attributes: bool,
    pub cache_mib: u32,
    pub document_cache_mib: u32,
    pub document_timeout_seconds: u32,
    pub icon_cache: usize,
    pub threads: u32,
    pub retain_seconds: u32,
    pub checkpoint_pages: u32,
    pub history: Vec<String>,
    pub filters: Vec<SavedFilter>,
    pub widths: [i32; 4],
    pub columns: [bool; 4],
    pub sort: String,
    pub descending: bool,
    pub geometry: Option<[i32; 4]>,
}
impl Default for Config {
    fn default() -> Self {
        let roots = Vec::new();
        Self {
            roots,
            all_drives: true,
            excluded_drives: vec![],
            targets: vec![],
            app_home: PathBuf::new(),
            index_store: PathBuf::new(),
            exclude: vec![],
            excluded_folder_names: vec![],
            excluded_names: vec![],
            index_dir: None,
            language: "system".into(),
            theme: "system".into(),
            font_family: String::new(),
            renderer: "femtovg".into(),
            mode: "balanced".into(),
            hotkey: "Ctrl+Alt+Space".into(),
            autostart: false,
            start_hidden: false,
            close_to_tray: true,
            escape_to_tray: true,
            topmost: false,
            trigram: false,
            sizes: true,
            modified: true,
            attributes: true,
            cache_mib: 8,
            document_cache_mib: Self::DEFAULT_DOCUMENT_CACHE_MIB,
            document_timeout_seconds: Self::DEFAULT_DOCUMENT_TIMEOUT_SECONDS,
            icon_cache: 128,
            threads: 1,
            retain_seconds: TRAY_RELEASE_SECONDS,
            checkpoint_pages: 1000,
            history: vec![],
            filters: vec![],
            widths: [260, 420, 96, 146],
            columns: [true; 4],
            sort: "name".into(),
            descending: false,
            geometry: None,
        }
    }
}
pub fn windows_korean() -> bool {
    use windows_sys::Win32::Globalization::{
        GetUserDefaultUILanguage, GetUserPreferredUILanguages, MUI_LANGUAGE_NAME,
    };
    let mut count = 0;
    let mut size = 0;
    // The first entry is the current user's most preferred display language; the buffer is a MULTI_SZ.
    unsafe {
        if GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            std::ptr::null_mut(),
            &mut size,
        ) != 0
            && size > 1
        {
            let mut buf = vec![0u16; size as usize];
            if GetUserPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                &mut count,
                buf.as_mut_ptr(),
                &mut size,
            ) != 0
            {
                let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                return String::from_utf16_lossy(&buf[..end])
                    .split('-')
                    .next()
                    .is_some_and(|s| s.eq_ignore_ascii_case("ko"));
            }
        }
        GetUserDefaultUILanguage() & 0x03ff == 0x12
    }
}
pub fn korean(setting: &str, system_korean: bool) -> bool {
    match setting {
        "ko" => true,
        "en" => false,
        _ => system_korean,
    }
}
pub fn home() -> Result<PathBuf> {
    let path = env::var_os("RSEEKLITE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("LOCALAPPDATA").map(|v| PathBuf::from(v).join("RSeekLite")))
        .context("LocalAppData is unavailable")?;
    Ok(std::path::absolute(path)?)
}
impl Config {
    pub const DEFAULT_DOCUMENT_TIMEOUT_SECONDS: u32 = 30;
    pub const DEFAULT_DOCUMENT_CACHE_MIB: u32 = 200;
    pub const MAX_DOCUMENT_CACHE_MIB: u32 = 4096;

    pub fn document_cache_mib(&self) -> u32 {
        self.document_cache_mib.min(Self::MAX_DOCUMENT_CACHE_MIB)
    }

    pub fn retention(&self) -> u32 {
        self.retain_seconds.clamp(TRAY_RELEASE_SECONDS, 600)
    }

    pub fn load() -> Result<Self> {
        let mut config: Self = match fs::read(home()?.join("settings.json")) {
            Ok(b) => serde_json::from_slice(&b).context("Invalid settings.json")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.into()),
        };
        config.resolve()?;
        Ok(config)
    }
    pub fn resolve(&mut self) -> Result<()> {
        self.app_home = home()?;
        self.index_store = self.store()?;
        self.targets = self.roots.clone();
        if self.all_drives {
            self.targets.extend(drives());
        }
        let folder_names = &self.excluded_folder_names;
        let names = &self.excluded_names;
        self.targets.retain(|p| {
            !folder_path_matches(p, folder_names)
                && !folder_path_matches(p, names)
                && !self
                    .excluded_drives
                    .iter()
                    .any(|r| crate::index::within(p, r))
        });
        self.targets.sort_by_key(|p| p.components().count());
        let mut unique = Vec::<PathBuf>::new();
        for p in self.targets.drain(..) {
            if !unique.iter().any(|r| crate::index::within(&p, r)) {
                unique.push(p)
            }
        }
        self.targets = unique;
        Ok(())
    }
    pub fn excludes_folder_name(&self, name: &OsStr) -> bool {
        folder_name_matches(name, &self.excluded_folder_names)
    }
    pub fn excludes_folder_path(&self, path: &Path) -> bool {
        folder_path_matches(path, &self.excluded_folder_names)
    }
    pub fn excludes_name(&self, name: &OsStr) -> bool {
        folder_name_matches(name, &self.excluded_names)
    }
    pub fn excludes_name_path(&self, path: &Path) -> bool {
        folder_path_matches(path, &self.excluded_names)
    }
    pub fn save(&self) -> Result<()> {
        let home = home()?;
        fs::create_dir_all(&home)?;
        atomic_write(
            &home.join("settings.json"),
            &serde_json::to_vec_pretty(self)?,
        )
    }
    pub fn store(&self) -> Result<PathBuf> {
        let p = self.index_dir.clone().unwrap_or(home()?.join("index"));
        ensure!(p.is_absolute(), "Index path must be absolute");
        Ok(p)
    }
    pub fn cache(&self) -> u32 {
        match self.mode.as_str() {
            "low" => 2,
            "fast" => 64,
            _ => self.cache_mib.clamp(1, 256),
        }
    }
}
fn folder_name_matches(name: &OsStr, excluded_names: &[String]) -> bool {
    excluded_names
        .iter()
        .any(|excluded| name.eq_ignore_ascii_case(OsStr::new(excluded)))
}

fn folder_path_matches(path: &Path, excluded_names: &[String]) -> bool {
    !excluded_names.is_empty()
        && path.components().any(|component| {
            matches!(component, Component::Normal(name) if folder_name_matches(name, excluded_names))
        })
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = temp_file(path.parent().context("missing parent")?)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

pub fn temp_file(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .rand_bytes(TEMP_RANDOM_LEN)
        .tempfile_in(dir)
}

pub fn is_temp_name(name: &str) -> bool {
    name.strip_prefix(TEMP_PREFIX)
        .is_some_and(|suffix| {
            suffix.len() == TEMP_RANDOM_LEN && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

/// Removes images left behind by an interrupted atomic write in `dir`.
pub fn remove_stale_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_str().is_some_and(is_temp_name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub fn drives() -> Vec<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    let mask = unsafe { GetLogicalDrives() };
    (0..26)
        .filter(|n| mask & (1 << n) != 0)
        .map(|n| PathBuf::from(format!("{}:\\", (b'A' + n) as char)))
        .filter(|p| {
            matches!(
                unsafe { GetDriveTypeW(crate::tray::wide(p).as_ptr()) },
                2..=6
            )
        })
        .collect()
}
