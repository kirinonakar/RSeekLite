use crate::index;
use anyhow::{Context, Result, bail, ensure};
use chrono::{Duration, Local, NaiveDate, TimeZone};
use regex::RegexBuilder;
use rusqlite::{Connection, functions::FunctionFlags, params_from_iter, types::Value};
use serde::Serialize;
use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration as Span, Instant},
};

#[derive(Clone, Default)]
pub struct Options {
    pub case: bool,
    pub word: bool,
    pub regex: bool,
    pub path: bool,
    pub sort: String,
    pub desc: bool,
    pub kind: i32,
    pub content: Option<crate::content::Request>,
}
pub struct Plan {
    pub sql: String,
    pub args: Vec<Value>,
    body: Option<crate::content::Filter>,
    limit: Option<u64>,
}
fn words(s: &str) -> Result<Vec<String>> {
    let mut words = vec![];
    let mut word = String::new();
    let mut quoted = false;
    for ch in s.chars() {
        match ch {
            '"' => quoted = !quoted,
            c if !quoted && (c.is_whitespace() || c == '|') => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                if c == '|' {
                    words.push("|".into())
                }
            }
            c => word.push(c),
        }
    }
    ensure!(!quoted, "Unclosed quote");
    if !word.is_empty() {
        words.push(word)
    }
    Ok(words)
}
fn comparison(s: &str) -> (&str, &str) {
    for op in [">=", "<=", ">", "<", "="] {
        if let Some(v) = s.strip_prefix(op) {
            return (op, v);
        }
    }
    ("=", s)
}
fn size(s: &str) -> Result<i64> {
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let n = s[..split].parse::<f64>()?;
    let mult: f64 = match s[split..].to_ascii_lowercase().as_str() {
        "" | "b" => 1.,
        "k" | "kb" | "kib" => 1024.,
        "m" | "mb" | "mib" => 1048576.,
        "g" | "gb" | "gib" => 1073741824.,
        "t" | "tb" | "tib" => 1099511627776.,
        _ => bail!("Invalid size unit"),
    };
    ensure!(n.is_finite() && n * mult < i64::MAX as f64, "Invalid size");
    Ok((n * mult) as i64)
}
fn day(s: &str) -> Result<(i64, i64)> {
    let now = Local::now().date_naive();
    let d = match s {
        "today" => now,
        "yesterday" => now - Duration::days(1),
        v => NaiveDate::parse_from_str(v, "%Y-%m-%d")?,
    };
    let start = |v: NaiveDate| {
        Local
            .from_local_datetime(&v.and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .map(|t| t.timestamp())
            .context("Invalid local date")
    };
    Ok((start(d)?, start(d.succ_opt().context("Date overflow")?)?))
}
struct Compiler<'a> {
    db: &'a Connection,
    opt: &'a Options,
    tri: bool,
    args: Vec<Value>,
    path: bool,
    functions: usize,
}
impl Compiler<'_> {
    fn arg(&mut self, v: impl Into<Value>) -> String {
        self.args.push(v.into());
        format!("?{}", self.args.len())
    }
    fn term(&mut self, term: &str) -> Result<String> {
        let (key, v) = term.split_once(':').unwrap_or(("", term));
        let key = key.to_ascii_lowercase();
        match key.as_str() {
            "file" | "folder" => {
                let test = if key == "file" {
                    "(f.attr & 16)=0"
                } else {
                    "(f.attr & 16)!=0"
                };
                return if v.is_empty() {
                    Ok(test.into())
                } else {
                    Ok(format!("({test} AND {})", self.text(v, false)?))
                };
            }
            "ext" => {
                let ext = v
                    .split(';')
                    .map(|s| self.arg(s.trim_start_matches('.').to_lowercase()))
                    .collect::<Vec<_>>()
                    .join(",");
                return Ok(format!("(f.attr & 16)=0 AND f.ext IN ({ext})"));
            }
            "path" => return self.text(v, true),
            "drive" => {
                self.path = true;
                let a = self.arg(format!(
                    "{}:",
                    v.trim_end_matches(['\\', ':']).to_lowercase()
                ));
                return Ok(format!("lower(substr(t.path,1,2))={a}"));
            }
            "size" => {
                let (op, n) = comparison(v);
                let a = self.arg(size(n)?);
                return Ok(format!("f.size {op} {a}"));
            }
            "dm" | "dc" => {
                let col = if key == "dm" { "f.mtime" } else { "f.ctime" };
                let (op, val) = comparison(v);
                let (lo, hi) = day(val)?;
                let a = self.arg(if op == ">" || op == "<=" { hi } else { lo });
                return Ok(match op {
                    "=" => format!("({col}>={a} AND {col}<{})", self.arg(hi)),
                    ">" | ">=" => format!("{col}>={a}"),
                    _ => format!("{col}<{a}"),
                });
            }
            "hidden" | "system" => {
                let bit = if key == "hidden" { 2 } else { 4 };
                let op = match v {
                    "1" | "yes" | "true" | "" => "!=",
                    "0" | "no" | "false" => "=",
                    _ => bail!("Invalid attribute filter"),
                };
                return Ok(format!("(f.attr & {bit}){op}0"));
            }
            _ => {}
        }
        self.text(term, self.opt.path)
    }
    fn text(&mut self, v: &str, path: bool) -> Result<String> {
        let field = if path {
            self.path = true;
            "t.path"
        } else {
            "f.name"
        };
        let wild = v.contains(['*', '?']);
        if self.opt.regex || wild || self.opt.word {
            let pat = if self.opt.regex {
                v.to_owned()
            } else if wild {
                format!(
                    "(?s)^{}$",
                    regex::escape(v).replace(r"\*", ".*").replace(r"\?", ".")
                )
            } else {
                format!(r"\b{}\b", regex::escape(v))
            };
            let re = RegexBuilder::new(&pat)
                .case_insensitive(!self.opt.case)
                .size_limit(4 << 20)
                .build()?;
            self.functions += 1;
            let fun = format!("test_{}", self.functions);
            self.db.create_scalar_function(
                fun.as_str(),
                1,
                FunctionFlags::SQLITE_DETERMINISTIC,
                move |ctx| Ok(re.is_match(ctx.get_raw(0).as_str()?)),
            )?;
            // A plain extension wildcard can use the extension B-tree before regex verification.
            if !path
                && !self.opt.regex
                && let Some(ext) = v.strip_prefix("*.")
                && !ext.contains(['*', '?', '.'])
                && !ext.is_empty()
            {
                let a = self.arg(ext.to_lowercase());
                return Ok(format!("(f.ext={a} AND {fun}({field}))"));
            }
            return Ok(format!("{fun}({field})"));
        }
        let folded = v.to_lowercase();
        let indexed = !path && self.tri && folded.chars().count() >= 3 && !folded.contains('\0');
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
        {
            if !path && !self.opt.case {
                let a = self.arg(folded);
                terms.push(format!("has(f.fold,{a})"));
            } else if path && !self.opt.case {
                let a = self.arg(folded);
                terms.push(format!("has(fold(t.path),{a})"));
            } else {
                let a = self.arg(v.to_owned());
                terms.push(format!("has({field},{a})"));
            }
        }
        Ok(format!("({})", terms.join(" AND ")))
    }
}
pub fn plan(db: &Connection, query: &str, opt: &Options, limit: Option<u64>) -> Result<Plan> {
    ensure!(query.len() <= 16384, "Query too long");
    let tri = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='grams')",
        [],
        |r| r.get(0),
    )?;
    db.create_scalar_function("has", 2, FunctionFlags::SQLITE_DETERMINISTIC, |c| {
        Ok(memchr::memmem::find(c.get_raw(0).as_bytes()?, c.get_raw(1).as_bytes()?).is_some())
    })?;
    db.create_scalar_function("fold", 1, FunctionFlags::SQLITE_DETERMINISTIC, |c| {
        Ok(c.get_raw(0).as_str()?.to_lowercase())
    })?;
    let mut c = Compiler {
        db,
        opt,
        tri,
        args: vec![],
        path: opt.sort == "path",
        functions: 0,
    };
    let mut groups = vec![];
    let mut group = vec![];
    let mut neg = false;
    let tokens = if opt.regex && !query.is_empty() {
        vec![query.into()]
    } else {
        words(query)?
    };
    ensure!(tokens.len() <= 128, "Too many search terms");
    for w in tokens {
        if !opt.regex && (w == "|" || w.eq_ignore_ascii_case("or")) {
            ensure!(!group.is_empty() && !neg, "Missing OR operand");
            groups.push(group.join(" AND "));
            group.clear();
            continue;
        }
        if !opt.regex && w.eq_ignore_ascii_case("and") {
            continue;
        }
        if !opt.regex && w.eq_ignore_ascii_case("not") {
            neg = !neg;
            continue;
        }
        let (s, invert) = if !opt.regex {
            w.strip_prefix('!').map_or((w.as_str(), neg), |s| (s, !neg))
        } else {
            (w.as_str(), false)
        };
        neg = false;
        let term = if opt.regex {
            c.text(s, opt.path)?
        } else {
            c.term(s)?
        };
        group.push(format!("{}({term})", if invert { "NOT " } else { "" }));
    }
    ensure!(
        !neg && (groups.is_empty() || !group.is_empty()),
        "Missing operand"
    );
    if !group.is_empty() {
        groups.push(group.join(" AND "))
    }
    let mut cond = if groups.is_empty() {
        "1".into()
    } else {
        groups.join(" OR ")
    };
    if opt.kind != 0 {
        let op = if opt.kind == 1 { "=" } else { "!=" };
        cond = format!("({cond}) AND (f.attr & 16){op}0");
    }
    let body = opt
        .content
        .as_ref()
        .map(|req| crate::content::Filter::new(req, opt.case, opt.word))
        .transpose()?;
    if let Some(body) = &body {
        let values = body
            .exts
            .iter()
            .map(|v| c.arg(v.clone()))
            .collect::<Vec<_>>()
            .join(",");
        cond = format!("({cond}) AND (f.attr & 16)=0 AND f.ext IN ({values})");
    }
    // Materialize one reconstructed path per directory. Scanning files in rowid
    // order avoids random reads and an extra full-path temporary table per file.
    let (cte, join) = if c.path {
        (
            "WITH RECURSIVE t(id,path) AS MATERIALIZED (SELECT 0,'' UNION ALL SELECT f.id,CASE WHEN f.parent=0 THEN f.name ELSE rtrim(t.path,'\\')||'\\'||f.name END FROM files f JOIN t ON f.parent=t.id WHERE (f.attr&16)!=0) ",
            " LEFT JOIN t ON t.id=f.parent",
        )
    } else {
        ("", "")
    };
    let full_path = "(CASE WHEN f.parent=0 THEN f.name ELSE rtrim(t.path,'\\')||'\\'||f.name END)";
    let cond = if c.path {
        cond.replace("t.path", full_path)
    } else {
        cond
    };
    let sort = match opt.sort.as_str() {
        "" | "name" => "f.fold".to_owned(),
        "path" => format!("{full_path} COLLATE NOCASE"),
        "size" => "f.size".into(),
        "date" => "f.mtime".into(),
        "id" => "f.id".into(),
        _ => bail!("Unknown sort column"),
    };
    let dir = if opt.desc { "DESC" } else { "ASC" };
    let lim = limit
        .filter(|_| body.is_none())
        .map(|n| format!(" LIMIT {}", n.min(i64::MAX as u64)))
        .unwrap_or_default();
    Ok(Plan {
        sql: format!(
            "{cte}SELECT f.id FROM files f{join} WHERE {cond} ORDER BY {sort} {dir},f.id {dir}{lim}"
        ),
        args: c.args,
        body,
        limit,
    })
}
pub fn stream(
    db: &Connection,
    plan: &Plan,
    cancel: Arc<AtomicBool>,
    mut emit: impl FnMut(i64) -> Result<()>,
) -> Result<(u64, Option<Span>, Span, u64)> {
    let start = Instant::now();
    let flag = cancel.clone();
    db.progress_handler(1024, Some(move || flag.load(Ordering::Relaxed)));
    let mut stmt = db.prepare(&plan.sql)?;
    let mut rows = stmt.query(params_from_iter(&plan.args))?;
    let mut n = 0;
    let mut first = None;
    let mut skipped = 0;
    while plan.limit.is_none_or(|limit| n < limit)
        && let Some(r) = rows.next()?
    {
        if cancel.load(Ordering::Relaxed) {
            bail!("Cancelled")
        }
        let id = r.get(0)?;
        if let Some(body) = &plan.body {
            match body.matches(&index::path(db, id)?, &cancel) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) if !cancel.load(Ordering::Relaxed) => {
                    skipped += 1;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        if n == 0 {
            first = Some(start.elapsed())
        }
        emit(id)?;
        n += 1;
    }
    Ok((n, first, start.elapsed(), skipped))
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
    let path = index::path(db, id)?;
    let native = path.as_os_str().to_owned();
    let mut st = db.prepare_cached("SELECT name,attr,size,mtime FROM files WHERE id=?")?;
    Ok(st.query_row([id], |r| {
        Ok(Hit {
            id,
            name: r.get(0)?,
            path,
            directory: r.get::<_, u32>(1)? & 16 != 0,
            size: r.get(2)?,
            modified: r.get(3)?,
            native,
        })
    })?)
}

impl Hit {
    pub fn json(&self) -> serde_json::Value {
        use std::os::windows::ffi::OsStrExt;
        let mut obj = serde_json::json!({"id":self.id,"name":self.name,"path":self.path.to_string_lossy(),"directory":self.directory,"size":self.size,"modified":self.modified});
        if self.path.to_str().is_none() {
            obj["path_utf16"] = serde_json::json!(self.native.encode_wide().collect::<Vec<_>>());
        }
        obj
    }
}
