use super::{Compiler, FULL_PATH, Mode, values};
use crate::{config::Config, content, index};
use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, functions::FunctionFlags, types::ValueRef};
use std::{os::windows::fs::MetadataExt, path::Path, sync::Mutex};

const DIRECTORY: &str = "(f.attr & 16)!=0";

pub(super) fn register(db: &Connection) -> Result<()> {
    let flags = FunctionFlags::SQLITE_DETERMINISTIC;
    db.create_scalar_function("file_extension", 1, flags, |c| {
        Ok(Path::new(c.get_raw(0).as_str()?)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_owned))
    })?;
    db.create_scalar_function("file_stem", 2, flags, |c| {
        let name = c.get_raw(0).as_str()?;
        Ok(if c.get::<u32>(1)? & 16 != 0 {
            name
        } else {
            Path::new(name)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(name)
        }
        .to_owned())
    })?;
    db.create_scalar_function("utf16_len", 1, flags, |c| {
        Ok(c.get_raw(0).as_str()?.encode_utf16().count() as i64)
    })?;
    Ok(())
}

impl Compiler<'_> {
    pub(super) fn advanced_term(&mut self, key: &str, value: &str, mode: Mode) -> Result<String> {
        match key {
            "extension" => {
                return self.text_property(
                    if mode.case {
                        "CASE WHEN (f.attr & 16)=0 THEN file_extension(f.name) END"
                    } else {
                        "f.ext"
                    },
                    value,
                    mode,
                );
            }
            "stem" | "basename" | "namepart" => {
                return self.text_property("file_stem(f.name,f.attr)", value, mode);
            }
            "pathpart" | "location" | "loc" => {
                self.path = true;
                return self.text_property("t.path", value, mode);
            }
            "filenamelength" | "len" | "namelength" => {
                return Ok(self.numeric("utf16_len(f.name)", values::numbers(value)?));
            }
            "chars" => return Ok(self.numeric("length(f.name)", values::numbers(value)?)),
            "root" => return Ok("f.parent=0".into()),
            "empty" => {
                return Ok(format!(
                    "({DIRECTORY} AND NOT EXISTS (SELECT 1 FROM files x WHERE x.parent=f.id))"
                ));
            }
            "parent" | "ancestor" => return self.parent_path(value, key == "ancestor"),
            "parentname" | "ancestorname" => {
                let test = self.text_property("x.name", value, mode)?;
                return Ok(if key == "parentname" {
                    format!("EXISTS (SELECT 1 FROM files x WHERE x.id=f.parent AND {test})")
                } else {
                    format!(
                        "EXISTS (WITH RECURSIVE p(id,parent,name) AS (
                         SELECT id,parent,name FROM files WHERE id=f.parent UNION ALL
                         SELECT a.id,a.parent,a.name FROM p JOIN files a ON a.id=p.parent
                     ) SELECT 1 FROM p x WHERE {test})"
                    )
                });
            }
            "depth" | "parents" | "parentcount" => {
                self.path = true;
                let function = self.path_number(|path| {
                    Some(
                        path.ancestors()
                            .skip(1)
                            .filter(|parent| parent.has_root())
                            .count() as i64,
                    )
                })?;
                return Ok(
                    self.numeric(&format!("{function}({FULL_PATH})"), values::numbers(value)?)
                );
            }
            "child"
            | "childfile"
            | "childfolder"
            | "childcount"
            | "childfilecount"
            | "childfoldercount"
            | "descendant"
            | "descendantfile"
            | "descendantfolder"
            | "descendantcount"
            | "descendantfilecount"
            | "descendantfoldercount"
            | "sibling"
            | "siblingfile"
            | "siblingfolder" => {
                return self.related(key, value, mode);
            }
            "filelist" | "filelistfile" => {
                if key == "filelistfile" {
                    use std::io::Read;
                    let path = Path::new(value);
                    let file = self
                        .access
                        .open(path, false, false, true)?
                        .ok_or_else(|| anyhow::anyhow!("File list is unavailable locally"))?;
                    const MAX_LIST_BYTES: u64 = 16 << 20;
                    let mut list = String::new();
                    file.take(MAX_LIST_BYTES + 1).read_to_string(&mut list)?;
                    ensure!(
                        list.len() as u64 <= MAX_LIST_BYTES,
                        "File list is too large"
                    );
                    return self.file_list(list.lines(), mode);
                }
                return self.file_list(value.split([';', '|']), mode);
            }
            "frn" | "fileid" | "parentfrn" | "parentfileid" => {
                let parent = key.starts_with("parent");
                let id = if parent { "f.parent" } else { "f.id" };
                let mut values = Vec::new();
                for value in value.split(';') {
                    let value = if let Some(hex) = value
                        .strip_prefix("0x")
                        .or_else(|| value.strip_prefix("0X"))
                    {
                        u64::from_str_radix(hex, 16)?
                    } else {
                        value.parse()?
                    };
                    let ref_column = if value >> 48 == 0 {
                        "(r.frn & 281474976710655)"
                    } else {
                        "r.frn"
                    };
                    values.push(format!("{ref_column}={}", self.arg(value as i64)));
                }
                return Ok(format!(
                    "EXISTS (SELECT 1 FROM refs r WHERE r.id={id} AND ({}))",
                    values.join(" OR ")
                ));
            }
            "da" => return self.accessed(value),
            "dupe" | "namepartdupe" | "attribdupe" | "dcdupe" | "dmdupe" | "sizedupe"
            | "dadupe" | "unique" => {
                return self.duplicates(key, value, mode);
            }
            "count" => {
                let count = value.parse::<u64>()?;
                self.count = Some(self.count.map_or(count, |before| before.min(count)));
                return Ok("1".into());
            }
            "content" => return self.contents(value, mode),
            _ => {}
        }
        if let Some((key, part)) = date_part(key) {
            let field = match key {
                "dm" => "f.mtime".into(),
                "dc" => "f.ctime".into(),
                "da" => {
                    let function = self.path_number(accessed_seconds)?;
                    format!("{function}({FULL_PATH})")
                }
                _ => unreachable!(),
            };
            self.functions += 1;
            let function = format!("test_{}", self.functions);
            self.db.create_scalar_function(
                function.as_str(),
                1,
                FunctionFlags::default(),
                move |ctx| {
                    Ok(ctx
                        .get::<Option<i64>>(0)?
                        .and_then(|stamp| part.project(stamp)))
                },
            )?;
            return Ok(self.numeric(&format!("{function}({field})"), part.test(value)?));
        }
        if let Some(extensions) = match key {
            "audio" => {
                Some("aac ac3 aif aiff amr ape au flac m4a mid midi mp2 mp3 ogg opus ra wav wma")
            }
            "video" => Some(
                "3g2 3gp asf avi flv m2ts m4v mkv mov mp4 mpeg mpg mts rm rmvb ts vob webm wmv",
            ),
            "pic" | "picture" | "image" => {
                Some("avif bmp gif heic heif ico jpeg jpg jxl png psd raw svg tif tiff webp")
            }
            "zip" | "compressed" => Some("7z bz2 cab gz lz lz4 rar tar tgz xz zip zst"),
            "exe" | "executable" => Some("bat cmd com exe msi msp ps1 scr"),
            "doc" | "document" => Some(
                "doc docm docx epub hwp hwpx md odf odg odp ods odt pdf ppt pptm pptx rtf text txt xls xlsm xlsx",
            ),
            _ => None,
        } {
            let files = self.file_extensions(extensions.split_whitespace());
            let term = self.name(value, mode)?;
            return Ok(format!("(({files}) AND ({term}))"));
        }
        self.property_term(key, value, mode)
    }

    fn text_property(&mut self, field: &str, value: &str, mode: Mode) -> Result<String> {
        if value.is_empty() {
            return Ok(format!("length({field})>0"));
        }
        self.matches_text(field, value.split(';'), mode, false)
    }

    fn parent_path(&mut self, value: &str, descendants: bool) -> Result<String> {
        let paths = value
            .split(';')
            .map(|value| {
                let value = value.replace('/', "\\");
                let path = if value.len() == 2 && value.ends_with(':') {
                    format!("{value}\\").into()
                } else {
                    Path::new(&value).to_path_buf()
                };
                ensure!(path.is_absolute(), "Expected an absolute folder path");
                Ok(path)
            })
            .collect::<Result<Vec<_>>>()?;
        self.path = true;
        let function = self.text_function(move |input| {
            let path = Path::new(input.as_str()?);
            Ok(paths.iter().any(|parent| {
                index::within(path, parent) && (descendants || index::within(parent, path))
            }))
        })?;
        Ok(format!("{function}(coalesce(t.path,''))"))
    }

    fn related(&mut self, key: &str, value: &str, mode: Mode) -> Result<String> {
        let descendants = key.starts_with("descendant");
        let siblings = key.starts_with("sibling");
        let count = key.ends_with("count");
        let kind = key.trim_end_matches("count");
        let kind = if kind.ends_with("file") {
            " AND (x.attr & 16)=0"
        } else if kind.ends_with("folder") {
            " AND (x.attr & 16)!=0"
        } else {
            ""
        };
        let (source, condition) = if descendants {
            ("walk x", "1")
        } else if siblings {
            (
                "files x",
                "x.parent=f.parent AND x.id!=f.id AND f.parent!=0",
            )
        } else {
            ("files x", "x.parent=f.id")
        };
        let walk = if descendants {
            "WITH RECURSIVE walk(id,attr,name) AS (
                SELECT id,attr,name FROM files WHERE parent=f.id UNION ALL
                SELECT y.id,y.attr,y.name FROM walk JOIN files y ON y.parent=walk.id
             ) "
        } else {
            ""
        };
        let predicate = if count {
            self.numeric(
                &format!("({walk}SELECT count(*) FROM {source} WHERE {condition}{kind})"),
                values::numbers(value)?,
            )
        } else {
            let test = self.text_property("x.name", value, mode)?;
            format!("EXISTS ({walk}SELECT 1 FROM {source} WHERE {condition}{kind} AND {test})")
        };
        Ok(if siblings {
            predicate
        } else {
            format!("({DIRECTORY} AND ({predicate}))")
        })
    }

    fn file_list<'v>(
        &mut self,
        values: impl IntoIterator<Item = &'v str>,
        mode: Mode,
    ) -> Result<String> {
        let (paths, names): (std::collections::HashSet<_>, std::collections::HashSet<_>) = values
            .into_iter()
            .filter(|text| !text.is_empty())
            .map(|text| {
                if mode.case {
                    text.to_owned()
                } else {
                    text.to_lowercase()
                }
            })
            .partition(|text| text.contains('\\'));
        let mut tests = Vec::new();
        for (list, field) in [
            (names, if mode.case { "f.name" } else { "f.fold" }),
            (paths, FULL_PATH),
        ] {
            if list.is_empty() {
                continue;
            }
            self.path |= field == FULL_PATH;
            let function = self.text_function(move |value| Ok(list.contains(value.as_str()?)))?;
            tests.push(if field == FULL_PATH && !mode.case {
                format!("{function}(fold({field}))")
            } else {
                format!("{function}({field})")
            });
        }
        if tests.is_empty() {
            return Ok("0".into());
        }
        Ok(format!("({})", tests.join(" OR ")))
    }

    fn accessed(&mut self, value: &str) -> Result<String> {
        self.path = true;
        let function = self.path_number(accessed_seconds)?;
        Ok(self.numeric(&format!("{function}({FULL_PATH})"), values::dates(value)?))
    }

    fn duplicates(&mut self, key: &str, value: &str, mode: Mode) -> Result<String> {
        let property = match key {
            "namepartdupe" => "stem",
            "attribdupe" => "attr",
            "dcdupe" => "dc",
            "dmdupe" => "dm",
            "sizedupe" => "size",
            "dadupe" => "da",
            _ => value,
        };
        let function = if property
            .split(';')
            .any(|property| super::query_key_name(property) == "da")
        {
            Some(self.path_number(accessed_seconds)?)
        } else {
            None
        };
        let columns = property
            .split(';')
            .map(|property| {
                Ok(match super::query_key_name(property).as_str() {
                    "" | "name" => if mode.case { "f.name" } else { "f.fold" }.into(),
                    "stem" | "namepart" => if mode.case {
                        "file_stem(f.name,f.attr)"
                    } else {
                        "fold(file_stem(f.name,f.attr))"
                    }
                    .into(),
                    "attributes" => "f.attr".into(),
                    "size" => "f.size".into(),
                    "ext" | "extension" => "f.ext".into(),
                    "dm" => "f.mtime".into(),
                    "dc" => "f.ctime".into(),
                    "da" => format!("{}({FULL_PATH})", function.as_ref().unwrap()),
                    _ => bail!("Unsupported duplicate property: {property}"),
                })
            })
            .collect::<Result<Vec<String>>>()?;
        let name = format!("duplicate_files_{}", self.ctes.len());
        let join = if function.is_some() {
            self.path = true;
            super::PATH_JOIN
        } else {
            ""
        };
        let columns = columns.join(",");
        let comparison = if key == "unique" { "=" } else { ">" };
        self.ctes.push(format!("{name} AS MATERIALIZED (
            SELECT id FROM (SELECT f.id,count(*) OVER (PARTITION BY {columns}) AS copies FROM files f{join})
            WHERE copies{comparison}1
        )"));
        Ok(format!("f.id IN (SELECT id FROM {name})"))
    }

    fn contents(&mut self, value: &str, mode: Mode) -> Result<String> {
        let cache_mib = self
            .opt
            .document_cache_mib
            .unwrap_or(Config::DEFAULT_DOCUMENT_CACHE_MIB);
        let filter = content_filter(value, mode, cache_mib)?.with_access(self.access.clone());
        // SQLite may evaluate a content predicate before the query's name terms.
        // Evaluate the keyword on this row before permitting a cloud read.
        let selector = self.cloud_selector.take();
        let narrowed = selector
            .as_ref()
            .map(|term| self.expression(term))
            .transpose()?;
        self.cloud_selector = selector;
        let narrowed = narrowed.as_deref().unwrap_or("0");
        let scanner = Mutex::new(filter.scanner());
        let timeouts = self
            .inline_timeouts
            .get_or_insert_with(Default::default)
            .clone();
        let request = self.cancel.clone();
        let finished = Default::default();
        self.path = true;
        self.functions += 1;
        let function = format!("test_{}", self.functions);
        self.db.create_scalar_function(
            function.as_str(),
            2,
            FunctionFlags::default(),
            move |ctx| {
                let field = ctx.get_raw(0);
                let path = Path::new(field.as_str()?);
                let cancel = content::Cancellation::new(&request, &finished);
                let narrowed = ctx.get::<bool>(1)?;
                let result = scanner
                    .lock()
                    .unwrap()
                    .matches_narrowed(path, false, &cancel, narrowed);
                if result
                    .as_ref()
                    .is_err_and(|e| e.is::<content::DocumentTimeout>())
                {
                    timeouts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(result.ok())
            },
        )?;
        Ok(format!(
            "CASE WHEN {DIRECTORY} THEN 0 ELSE {function}({FULL_PATH},coalesce(({narrowed}),0)) END"
        ))
    }

    pub(super) fn path_number(
        &mut self,
        test: impl Fn(&Path) -> Option<i64> + Send + std::panic::UnwindSafe + 'static,
    ) -> Result<String> {
        self.path = true;
        self.functions += 1;
        let name = format!("test_{}", self.functions);
        let root = self.opt.allow_root.clone();
        self.db
            .create_scalar_function(name.as_str(), 1, FunctionFlags::default(), move |ctx| {
                let field = ctx.get_raw(0);
                Ok(match field {
                    ValueRef::Null => None,
                    field => {
                        let path = Path::new(field.as_str()?);
                        if root
                            .as_ref()
                            .is_some_and(|root| root.resolve(path).is_err())
                        {
                            None
                        } else {
                            test(path)
                        }
                    }
                })
            })?;
        Ok(name)
    }
}

pub(super) fn content_filter(value: &str, mode: Mode, cache_mib: u32) -> Result<content::Filter> {
    ensure!(
        !mode.normalizes(),
        "Content search does not support text normalization modifiers"
    );
    ensure!(!value.is_empty(), "Enter content search text");
    let pattern = mode.pattern(value, false)?;
    content::Filter::from_pattern(pattern.as_str(), true, value.len() * 4 + 12, cache_mib)
}

fn accessed_seconds(path: &Path) -> Option<i64> {
    let ticks = std::fs::symlink_metadata(path).ok()?.last_access_time();
    (ticks != 0).then(|| (ticks / 10_000_000) as i64 - 11_644_473_600)
}

fn date_part(key: &str) -> Option<(&'static str, values::DatePart)> {
    use values::DatePart::*;
    let (key, part) = [
        ("datemodified", "dm"),
        ("datecreated", "dc"),
        ("dateaccessed", "da"),
        ("dm", "dm"),
        ("dc", "dc"),
        ("da", "da"),
    ]
    .into_iter()
    .find_map(|(prefix, key_name)| key.strip_prefix(prefix).map(|p| (key_name, p)))?;
    Some((
        key,
        match part {
            "date" => Date,
            "year" => Year,
            "month" => Month,
            "day" => Day,
            "dayofweek" | "dow" => Weekday,
            "hour" => Hour,
            "time" => Time,
            _ => return None,
        },
    ))
}
