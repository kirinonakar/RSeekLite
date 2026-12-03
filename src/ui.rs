use crate::{
    Column, DriveChoice, FileRow, MainWindow,
    config::{self, Config},
    index,
    search::{self, Hit, Options},
    shell, tray,
};
use anyhow::{Context, Result, ensure};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::Connection;
use slint::{
    ComponentHandle, Image, Model, ModelNotify, ModelRc, ModelTracker, Rgba8Pixel,
    SharedPixelBuffer, SharedString, VecModel,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    hash::{Hash, Hasher},
    io::{BufWriter, Write},
    os::windows::fs::FileExt,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};
const PAGE: usize = 48;
#[derive(Clone, Default)]
struct Selection {
    ranges: BTreeMap<usize, usize>,
    all: bool,
    anchor: usize,
}
impl Selection {
    fn has(&self, i: usize) -> bool {
        self.all
            ^ self
                .ranges
                .range(..=i)
                .next_back()
                .is_some_and(|(_, b)| *b >= i)
    }
    fn choose(&mut self, i: usize, ctrl: bool, shift: bool) {
        if shift {
            self.all = false;
            self.ranges.clear();
            self.ranges.insert(i.min(self.anchor), i.max(self.anchor));
            return;
        }
        if !ctrl {
            self.all = false;
            self.ranges.clear();
        }
        self.anchor = i;
        if let Some((&a, &b)) = self
            .ranges
            .range(..=i)
            .next_back()
            .filter(|(_, b)| **b >= i)
        {
            self.ranges.remove(&a);
            if a < i {
                self.ranges.insert(a, i - 1);
            }
            if b > i {
                self.ranges.insert(i + 1, b);
            }
        } else {
            self.ranges.insert(i, i);
        }
    }
}
enum Req {
    Page(usize),
    Copy(Selection, bool),
    Export(PathBuf),
    Stop,
}
struct Data {
    hit: Hit,
    pixels: Option<Arc<Vec<u8>>>,
}
struct Rows {
    notify: ModelNotify,
    count: Cell<usize>,
    fingerprint: Cell<Option<u64>>,
    pages: RefCell<HashMap<usize, Vec<(Hit, FileRow)>>>,
    waiting: RefCell<HashSet<usize>>,
    sel: RefCell<Selection>,
    send: RefCell<Option<Sender<Req>>>,
}
impl Rows {
    fn new() -> Self {
        Self {
            notify: Default::default(),
            count: Cell::new(0),
            fingerprint: Cell::new(None),
            pages: Default::default(),
            waiting: Default::default(),
            sel: Default::default(),
            send: Default::default(),
        }
    }
    fn msg(&self, r: Req) {
        if let Some(tx) = self.send.borrow().as_ref() {
            tx.send(r).ok();
        }
    }
    fn reset(&self) {
        self.msg(Req::Stop);
        self.count.set(0);
        self.fingerprint.set(None);
        self.pages.borrow_mut().clear();
        self.waiting.borrow_mut().clear();
        *self.sel.borrow_mut() = Default::default();
        self.notify.reset();
    }
    fn size(&self, n: usize) {
        let old = self.count.replace(n);
        if n > old {
            self.notify.row_added(old, n - old);
        }
    }
    fn page(&self, start: usize, items: Vec<Data>) {
        self.waiting.borrow_mut().remove(&start);
        let values = items
            .into_iter()
            .map(|d| {
                let h = d.hit;
                let row = FileRow {
                    name: h.name.clone().into(),
                    path: h
                        .path
                        .parent()
                        .unwrap_or(&h.path)
                        .to_string_lossy()
                        .as_ref()
                        .into(),
                    size: h
                        .size
                        .map(|n| {
                            if n < 1024 {
                                format!("{n} B")
                            } else if n < 1048576 {
                                format!("{:.1} KB", n as f64 / 1024.)
                            } else {
                                format!("{:.1} MB", n as f64 / 1048576.)
                            }
                        })
                        .unwrap_or_default()
                        .into(),
                    date: h
                        .modified
                        .and_then(|n| chrono::DateTime::from_timestamp(n, 0))
                        .map(|d| {
                            d.with_timezone(&chrono::Local)
                                .format("%Y-%m-%d %H:%M")
                                .to_string()
                        })
                        .unwrap_or_default()
                        .into(),
                    icon: d
                        .pixels
                        .map(|p| {
                            Image::from_rgba8_premultiplied(
                                SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&p, 16, 16),
                            )
                        })
                        .unwrap_or_default(),
                    selected: false,
                };
                (h, row)
            })
            .collect::<Vec<_>>();
        let n = values.len();
        {
            let mut pages = self.pages.borrow_mut();
            if pages.len() >= 12 && !pages.contains_key(&start) {
                let key = *pages.keys().max_by_key(|k| k.abs_diff(start)).unwrap();
                pages.remove(&key);
            }
            pages.insert(start, values);
        }
        for i in start..start + n {
            self.notify.row_changed(i)
        }
    }
    fn update_selection(&self) {
        let pages = self.pages.borrow();
        for (&first, rows) in pages.iter() {
            for index in first..first + rows.len() {
                self.notify.row_changed(index);
            }
        }
    }
    fn selected(&self, i: usize) -> Option<Hit> {
        self.pages
            .borrow()
            .get(&(i / PAGE * PAGE))?
            .get(i % PAGE)
            .map(|(h, _)| h.clone())
    }
}
impl Model for Rows {
    type Data = FileRow;
    fn row_count(&self) -> usize {
        self.count.get()
    }
    fn row_data(&self, i: usize) -> Option<FileRow> {
        if i >= self.count.get() {
            return None;
        }
        let start = i / PAGE * PAGE;
        if let Some((_, row)) = self
            .pages
            .borrow()
            .get(&start)
            .and_then(|v| v.get(i % PAGE))
        {
            let mut r = row.clone();
            r.selected = self.sel.borrow().has(i);
            return Some(r);
        }
        if self.waiting.borrow_mut().insert(start) {
            self.msg(Req::Page(start));
        }
        Some(FileRow::default())
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}
struct State {
    ui: slint::Weak<MainWindow>,
    rows: Rc<Rows>,
    config: RefCell<Config>,
    generation: Cell<u64>,
    cancel: RefCell<Arc<AtomicBool>>,
    debounce: slint::Timer,
    refresh_timer: slint::Timer,
    searching: Cell<bool>,
    refreshing: Cell<bool>,
    refresh_again: Cell<bool>,
    idle: slint::Timer,
    hidden: Cell<bool>,
}
thread_local! {static STATE:RefCell<Option<Rc<State>>>=const{RefCell::new(None)};}
fn state(f: impl FnOnce(&State, &MainWindow)) {
    let s = STATE.with(|v| v.borrow().clone());
    if let Some(s) = s
        && let Some(w) = s.ui.upgrade()
    {
        f(&s, &w);
    }
}
fn post(generation: u64, cb: impl FnOnce(&State, &MainWindow) + Send + 'static) {
    slint::invoke_from_event_loop(move || {
        state(|s, w| {
            if s.generation.get() == generation {
                cb(s, w)
            }
        })
    })
    .ok();
}
fn localized_error(w: &MainWindow, e: &anyhow::Error) -> String {
    let msg = format!("{e:#}");
    if !w.get_ko() {
        return msg;
    }
    for (en, ko) in [
        ("Select a loaded result", "검색 결과를 선택하세요"),
        (
            "File or folder no longer exists",
            "파일 또는 폴더가 이동되었거나 삭제되었습니다",
        ),
        ("Unclosed quote", "검색어의 따옴표를 닫아 주세요"),
        ("Missing operand", "검색 조건을 입력하세요"),
        (
            "Use absolute indexing paths",
            "검색 대상과 제외 경로는 절대 경로로 입력하세요",
        ),
        ("Index unavailable", "인덱스를 준비하고 있습니다"),
        ("Invalid shortcut", "단축키 형식을 확인하세요"),
        (
            "Use a modifier and key",
            "보조 키와 일반 키를 함께 지정하세요",
        ),
        ("regex parse error", "정규식 구문 오류"),
    ] {
        if msg.starts_with(en) {
            return if en == "regex parse error" {
                msg.replacen(en, ko, 1)
            } else {
                ko.to_owned()
            };
        }
    }
    format!("오류 · {msg}")
}
fn error(res: Result<()>) {
    if let Err(e) = res {
        state(|_, w| w.set_status(localized_error(w, &e).into()));
    }
}
fn id_at(file: &File, i: usize) -> Result<i64> {
    let mut bytes = [0; 8];
    let mut pos = 0;
    while pos < 8 {
        let n = file.seek_read(&mut bytes[pos..], (i as u64) * 8 + pos as u64)?;
        ensure!(n > 0, "Incomplete result page");
        pos += n;
    }
    Ok(i64::from_le_bytes(bytes))
}

#[cfg(test)]
#[test]
fn reading_result_pages_does_not_move_the_writer() {
    let spool = tempfile::NamedTempFile::new().unwrap();
    let reader = spool.reopen().unwrap();
    let mut writer = BufWriter::new(spool.as_file());
    for row in 0..PAGE * 8 {
        writer.write_all(&(row as i64).to_le_bytes()).unwrap();
        if row % PAGE == PAGE - 1 {
            writer.flush().unwrap();
            assert_eq!(id_at(&reader, 0).unwrap(), 0);
            assert_eq!(id_at(&reader, row / 2).unwrap(), (row / 2) as i64);
        }
    }
    for row in 0..PAGE * 8 {
        assert_eq!(id_at(&reader, row).unwrap(), row as i64);
    }
}
struct Icons {
    map: HashMap<(String, bool), Option<Arc<Vec<u8>>>>,
    limit: usize,
}
fn load_page(
    db: &Connection,
    file: &File,
    start: usize,
    n: usize,
    icons: &mut Icons,
) -> Result<Vec<Data>> {
    let mut data = Vec::new();
    for i in start..(start + PAGE).min(n) {
        let hit = search::hit(db, id_at(file, i)?)?;
        let key = (
            hit.path
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase(),
            hit.directory,
        );
        if icons.map.len() >= icons.limit && !icons.map.contains_key(&key) {
            icons.map.clear();
        }
        let pixels = icons
            .map
            .entry(key.clone())
            .or_insert_with(|| shell::icon(&key.0, key.1).map(Arc::new))
            .clone();
        data.push(Data { hit, pixels });
    }
    Ok(data)
}
fn page(
    db: &Connection,
    file: &File,
    start: usize,
    n: usize,
    icons: &mut Icons,
    generation: u64,
) -> Result<()> {
    let data = load_page(db, file, start, n, icons)?;
    post(generation, move |s, _| s.rows.page(start, data));
    Ok(())
}
fn task(
    db: &Connection,
    file: &File,
    n: usize,
    req: Req,
    icons: &mut Icons,
    generation: u64,
    cancel: &AtomicBool,
) -> Result<bool> {
    match req {
        Req::Stop => return Ok(false),
        Req::Page(start) => page(db, file, start, n, icons, generation)?,
        Req::Copy(sel, name) => {
            let mut text = String::new();
            for i in 0..n {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                if sel.has(i) {
                    let h = search::hit(db, id_at(file, i)?)?;
                    if !text.is_empty() {
                        text.push_str("\r\n")
                    }
                    if name {
                        text.push_str(&h.name)
                    } else {
                        text.push_str(&h.path.to_string_lossy())
                    }
                }
            }
            shell::copy(text)?;
        }
        Req::Export(dest) => {
            let parent = dest.parent().context("No export directory")?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            {
                let mut w = BufWriter::new(tmp.as_file_mut());
                w.write_all(b"\xef\xbb\xbfName\tPath\tBytes\tModified\r\n")?;
                for i in 0..n {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(false);
                    }
                    let h = search::hit(db, id_at(file, i)?)?;
                    writeln!(
                        w,
                        "{}\t{}\t{}\t{}",
                        h.name,
                        h.path.display(),
                        h.size.map(|n| n.to_string()).unwrap_or_default(),
                        h.modified.map(|n| n.to_string()).unwrap_or_default()
                    )?;
                }
                w.flush()?;
            }
            tmp.persist(dest)?;
            post(generation, |_, w| {
                w.set_status(
                    if w.get_ko() {
                        "내보내기 완료"
                    } else {
                        "Export complete"
                    }
                    .into(),
                )
            });
        }
    }
    Ok(true)
}
struct Refresh {
    sender: Sender<Req>,
    cached: Vec<(usize, Vec<Hit>)>,
}
fn worker(
    c: Config,
    q: String,
    opt: Options,
    mut generation: u64,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Req>,
    refresh: Option<Refresh>,
) -> Result<()> {
    let _cleanup = index::ReaderCleanup(&c);
    let db = index::reader(&c)?;
    db.execute_batch("BEGIN")?;
    let plan = search::plan(&db, &q, &opt, None)?;
    let temp = tempfile::NamedTempFile::new_in(config::home()?.join("scratch"))?;
    let file = temp.reopen()?;
    // Windows positional reads can move the handle's file pointer. Reopen gives a separate cursor.
    let mut out = BufWriter::new(temp.as_file());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut n = 0;
    let mut last = Instant::now();
    let mut icons = Icons {
        map: HashMap::new(),
        limit: c.icon_cache.clamp(1, 2048),
    };
    let mut later = vec![];
    let (_, _, elapsed, skipped) = search::stream(&db, &plan, cancel.clone(), |id| {
        id.hash(&mut hasher);
        out.write_all(&id.to_le_bytes())?;
        n += 1;
        if refresh.is_none() && (n == 1 || n == PAGE || last.elapsed() >= Duration::from_millis(65))
        {
            out.flush()?;
            let count = n;
            post(generation, move |s, _| s.rows.size(count));
            if n == 1 || n == PAGE {
                page(&db, &file, 0, n, &mut icons, generation)?;
            }
            for req in rx.try_iter().take(32) {
                match req {
                    Req::Page(_) => {
                        task(&db, &file, n, req, &mut icons, generation, &cancel)?;
                    }
                    Req::Stop => anyhow::bail!("Cancelled"),
                    _ => later.push(req),
                }
            }
            last = Instant::now();
        }
        Ok(())
    })?;
    out.flush()?;
    let fingerprint = hasher.finish();
    if let Some(refresh) = refresh {
        let mut updated_pages = Vec::new();
        for (start, previous) in refresh.cached {
            let unchanged = previous.iter().enumerate().all(|(offset, old)| {
                id_at(&file, start + offset)
                    .ok()
                    .and_then(|id| search::hit(&db, id).ok())
                    .as_ref()
                    == Some(old)
            });
            if !unchanged {
                updated_pages.push((start, load_page(&db, &file, start, n, &mut icons)?));
            }
        }
        let (chosen, reply) = mpsc::sync_channel(1);
        let candidate = cancel.clone();
        post(generation, move |s, w| {
            s.refreshing.set(false);
            let same = s.rows.count.get() == n && s.rows.fingerprint.get() == Some(fingerprint);
            if !same {
                s.rows.reset();
                w.set_current(-1);
            } else {
                for (start, data) in updated_pages {
                    s.rows.page(start, data);
                }
            }
            s.cancel.replace(candidate).store(true, Ordering::Relaxed);
            s.rows.send.replace(Some(refresh.sender));
            let waiting = std::mem::take(&mut *s.rows.waiting.borrow_mut());
            for start in waiting {
                if start < n {
                    s.rows.msg(Req::Page(start));
                }
            }
            let next = generation + 1;
            s.generation.set(next);
            let _ = chosen.send(next);
            if s.refresh_again.replace(false) {
                schedule_refresh(s);
            }
        });
        generation = reply
            .recv_timeout(Duration::from_secs(2))
            .context("Search updated")?;
    }
    post(generation, move |s, w| {
        s.rows.size(n);
        s.rows.fingerprint.set(Some(fingerprint));
        s.searching.set(false);
        if s.refresh_again.replace(false) {
            schedule_refresh(s);
        }
        w.set_status(
            format!(
                "{} {}   ·   {:.1} ms{}",
                n,
                if w.get_ko() { "개 결과" } else { "results" },
                elapsed.as_secs_f64() * 1000.,
                if skipped > 0 {
                    format!(
                        "   ·   {} {}",
                        skipped,
                        if w.get_ko() {
                            "개 읽기 생략"
                        } else {
                            "skipped"
                        }
                    )
                } else {
                    String::new()
                }
            )
            .into(),
        );
    });

    for req in later.into_iter().chain(rx) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match task(&db, &file, n, req, &mut icons, generation, &cancel) {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => post(generation, move |_, w| w.set_status(e.to_string().into())),
        }
    }
    Ok(())
}
fn search(s: &State, w: &MainWindow) {
    if s.hidden.get() {
        return;
    }
    s.cancel.borrow().store(true, Ordering::Relaxed);
    s.rows.reset();
    w.set_current(-1);
    s.generation.set(s.generation.get() + 1);
    s.searching.set(false);
    s.refreshing.set(false);
    s.refresh_again.set(false);
    s.refresh_timer.stop();
    run_search(s, w, false);
}
fn schedule_refresh(s: &State) {
    if s.refreshing.get() || s.searching.get() {
        s.refresh_again.set(true);
        return;
    }
    if !s.refresh_timer.running() {
        s.refresh_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(650),
            || {
                state(|s, w| {
                    if !s.hidden.get()
                        && !w.get_settings()
                        && !w.get_query().trim().is_empty()
                        && !w.get_body_enabled()
                    {
                        if s.rows.fingerprint.get().is_some() {
                            run_search(s, w, true);
                        } else if s.debounce.running() {
                            schedule_refresh(s);
                        } else {
                            search(s, w);
                        }
                    }
                })
            },
        );
    }
}
fn run_search(s: &State, w: &MainWindow, refreshing: bool) {
    let generation = s.generation.get();
    let q = w.get_query().to_string();
    let c = s.config.borrow().clone();
    s.debounce.stop();
    let body = w.get_body_query().to_string();
    if (q.trim().is_empty() && !w.get_body_enabled())
        || (w.get_body_enabled() && body.trim().is_empty())
    {
        w.set_status(
            if w.get_ko() {
                if w.get_body_enabled() {
                    "본문 검색어를 입력하세요"
                } else {
                    "검색어를 입력하세요"
                }
            } else if w.get_body_enabled() {
                "Enter text to search in files"
            } else {
                "Enter a search term"
            }
            .into(),
        );
        return;
    }
    let request = w.get_body_enabled().then(|| crate::content::Request {
        text: body,
        types: ["text", "office", "all", "custom"][w.get_body_preset() as usize].into(),
        extensions: w.get_body_extensions().to_string(),
    });
    let opt = Options {
        content: request,
        kind: w.get_kind(),
        case: w.get_sensitive(),
        word: w.get_whole(),
        regex: w.get_regex_mode(),
        path: w.get_full_path(),
        sort: c.sort.clone(),
        desc: c.descending,
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    if refreshing {
        s.refreshing.set(true);
        let cached = s
            .rows
            .pages
            .borrow()
            .iter()
            .map(|(start, rows)| (*start, rows.iter().map(|(hit, _)| hit.clone()).collect()))
            .collect();
        let refresh = Refresh { sender: tx, cached };
        std::thread::spawn(move || {
            if worker(c, q, opt, generation, cancel, rx, Some(refresh)).is_err() {
                post(generation, |s, _| {
                    s.refreshing.set(false);
                    if s.refresh_again.replace(false) {
                        schedule_refresh(s);
                    }
                });
            }
        });
        return;
    }
    s.searching.set(true);
    *s.cancel.borrow_mut() = cancel.clone();
    s.rows.send.replace(Some(tx));
    let rx = RefCell::new(Some(rx));
    w.set_status(
        if w.get_ko() {
            "검색 중…"
        } else {
            "Searching…"
        }
        .into(),
    );
    s.debounce.start(
        slint::TimerMode::SingleShot,
        Duration::from_millis(35),
        move || {
            let (c, q, opt, cancel) = (c.clone(), q.clone(), opt.clone(), cancel.clone());
            let rx = rx.borrow_mut().take();
            if let Some(rx) = rx {
                std::thread::spawn(move || {
                    if let Err(e) = worker(c, q, opt, generation, cancel.clone(), rx, None)
                        && !cancel.load(Ordering::Relaxed)
                    {
                        post(generation, move |s, w| {
                            s.searching.set(false);
                            if s.refresh_again.replace(false) {
                                schedule_refresh(s);
                            }
                            w.set_status(localized_error(w, &e).into())
                        });
                    }
                });
            }
        },
    );
}
fn strings(label: &str, v: &[String]) -> ModelRc<SharedString> {
    Rc::new(VecModel::from(
        std::iter::once(label)
            .chain(v.iter().map(String::as_str))
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
    .into()
}
fn columns(w: &MainWindow, c: &Config) {
    let keys = ["name", "path", "size", "date"];
    let labels = if w.get_ko() {
        ["파일명", "경로", "크기", "수정 날짜"]
    } else {
        ["Name", "Path", "Size", "Modified"]
    };
    w.set_columns(
        Rc::new(VecModel::from(
            (0..4)
                .map(|i| Column {
                    label: format!(
                        "{}{}",
                        labels[i],
                        if keys[i] == c.sort {
                            if c.descending { " ▼" } else { " ▲" }
                        } else {
                            ""
                        }
                    )
                    .into(),
                    shown: c.columns[i],
                    width: c.widths[i].clamp(48, 1600) as f32,
                })
                .collect::<Vec<_>>(),
        ))
        .into(),
    );
}
thread_local! {static WINDOWS_FONTS:Vec<String>=shell::font_families();}
fn setup(w: &MainWindow, c: &Config) {
    let join = |v: &[PathBuf]| {
        v.iter()
            .map(|p| p.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" | ")
            .into()
    };
    let mut drives = config::drives();
    for d in &c.excluded_drives {
        if !drives.contains(d) {
            drives.push(d.clone());
        }
    }
    w.set_all_drives(c.all_drives);
    w.set_drive_choices(
        Rc::new(VecModel::from(
            drives
                .iter()
                .map(|p| DriveChoice {
                    path: p.to_string_lossy().as_ref().into(),
                    excluded: c.excluded_drives.contains(p),
                })
                .collect::<Vec<_>>(),
        ))
        .into(),
    );
    w.set_roots(join(&c.roots));
    w.set_excludes(join(&c.exclude));
    w.set_store_path(
        c.index_dir
            .as_deref()
            .unwrap_or(Path::new(""))
            .to_string_lossy()
            .as_ref()
            .into(),
    );
    w.set_system_ko(config::windows_korean());
    w.set_language(match c.language.as_str() {
        "ko" => 1,
        "en" => 2,
        _ => 0,
    });
    w.set_startup(c.autostart);
    w.set_hidden_start(c.start_hidden);
    w.set_close_tray(c.close_to_tray);
    w.set_esc_tray(c.escape_to_tray);
    w.set_top(c.topmost);
    w.set_hotkey(c.hotkey.as_str().into());
    w.set_grams(c.trigram);
    w.set_sizes(c.sizes);
    w.set_dates(c.modified);
    w.set_attrs(c.attributes);
    w.set_mode(match c.mode.as_str() {
        "low" => 0,
        "fast" => 2,
        _ => 1,
    });
    w.set_theme(match c.theme.as_str() {
        "dark" => 2,
        "light" => 1,
        _ => 0,
    });
    w.set_renderer(i32::from(c.renderer == "femtovg"));
    let families = WINDOWS_FONTS.with(Clone::clone);
    let default = families
        .iter()
        .find(|f| f.eq_ignore_ascii_case("Noto Sans CJK JP"))
        .map_or("Segoe UI", String::as_str);
    let selected = families.iter().position(|f| f == &c.font_family);
    let auto = if w.get_ko() {
        format!("자동 ({default})")
    } else {
        format!("Automatic ({default})")
    };
    w.set_font_choices(strings(&auto, &families));
    w.set_font_choice(selected.map_or(0, |i| i as i32 + 1));
    w.set_font_family(selected.map_or(default, |i| families[i].as_str()).into());
    w.set_cache_mib(c.cache_mib.to_string().into());
    w.set_icon_cache(c.icon_cache.to_string().into());
    w.set_threads(c.threads.to_string().into());
    w.set_retention(c.retain_seconds.to_string().into());
    w.set_release_maps(c.release_maps);
    w.set_checkpoint(c.checkpoint_pages.to_string().into());
    w.set_history(strings(
        if w.get_ko() {
            "검색 기록"
        } else {
            "History"
        },
        &c.history,
    ));
    w.set_saved(strings(
        if w.get_ko() {
            "저장한 필터"
        } else {
            "Saved filters"
        },
        &c.filters,
    ));
    columns(w, c);
}
fn save(s: &State, w: &MainWindow) -> Result<()> {
    let mut c = s.config.borrow().clone();
    let split = |v: SharedString| {
        v.split('|')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(PathBuf::from)
            .collect::<Vec<_>>()
    };
    c.roots = split(w.get_roots());
    c.exclude = split(w.get_excludes());
    c.all_drives = w.get_all_drives();
    c.excluded_drives = w
        .get_drive_choices()
        .iter()
        .filter(|d| d.excluded)
        .map(|d| PathBuf::from(d.path.as_str()))
        .collect();
    ensure!(
        c.roots.iter().chain(&c.exclude).all(|p| p.is_absolute()),
        "Use absolute indexing paths"
    );
    c.index_dir =
        (!w.get_store_path().trim().is_empty()).then(|| PathBuf::from(w.get_store_path().trim()));
    c.resolve()?;
    c.cache_mib = w.get_cache_mib().parse::<u32>()?.clamp(1, 256);
    c.icon_cache = w.get_icon_cache().parse::<usize>()?.clamp(1, 2048);
    c.threads = w.get_threads().parse::<u32>()?.clamp(1, 8);
    c.retain_seconds = w.get_retention().parse::<u32>()?.min(600);
    c.checkpoint_pages = w.get_checkpoint().parse::<u32>()?.clamp(32, 16384);
    c.release_maps = w.get_release_maps();
    c.hotkey = w.get_hotkey().to_string();
    tray::hotkey(&c.hotkey)?;
    c.language = ["system", "ko", "en"][w.get_language() as usize].into();
    c.theme = ["system", "light", "dark"][w.get_theme() as usize].into();
    c.font_family = WINDOWS_FONTS.with(|fonts| {
        usize::try_from(w.get_font_choice() - 1)
            .ok()
            .and_then(|i| fonts.get(i))
            .cloned()
            .unwrap_or_default()
    });
    c.mode = ["low", "balanced", "fast"][w.get_mode() as usize].into();
    c.renderer = if w.get_renderer() == 0 {
        "software"
    } else {
        "femtovg"
    }
    .into();
    c.start_hidden = w.get_hidden_start();
    c.close_to_tray = w.get_close_tray();
    c.escape_to_tray = w.get_esc_tray();
    c.topmost = w.get_top();
    c.trigram = w.get_grams();
    c.sizes = w.get_sizes();
    c.modified = w.get_dates();
    c.attributes = w.get_attrs();
    if c.autostart != w.get_startup() {
        tray::startup(w.get_startup())?;
        c.autostart = w.get_startup();
    }
    let old = s.config.borrow();
    let reindex = index::signature(&old)? != index::signature(&c)? || old.index_dir != c.index_dir;
    drop(old);
    c.save()?;
    *s.config.borrow_mut() = c.clone();
    setup(w, &c);
    w.set_settings(false);
    engine_text(
        w,
        &fs::read_to_string(config::home()?.join("engine.txt")).unwrap_or_default(),
    );
    tray::signal(if reindex { "reload" } else { "preferences" })?;
    search(s, w);
    Ok(())
}
fn remember(s: &State, w: &MainWindow, bookmark: bool) -> Result<()> {
    let q = w.get_query().to_string();
    if q.trim().is_empty() {
        return Ok(());
    }
    let mut c = s.config.borrow_mut();
    let list = if bookmark {
        &mut c.filters
    } else {
        &mut c.history
    };
    list.retain(|v| v != &q);
    list.insert(0, q);
    list.truncate(64);
    w.set_history(strings(
        if w.get_ko() {
            "검색 기록"
        } else {
            "History"
        },
        &c.history,
    ));
    w.set_saved(strings(
        if w.get_ko() {
            "저장한 필터"
        } else {
            "Saved filters"
        },
        &c.filters,
    ));
    c.save()
}
fn native(s: &State, i: usize) -> Result<Hit> {
    let h = s.rows.selected(i).context("Select a loaded result")?;
    ensure!(h.path.try_exists()?, "File or folder no longer exists");
    Ok(h)
}
fn act(s: &State, w: &MainWindow, id: &str) -> Result<()> {
    let i = w.get_current().max(0) as usize;
    match id {
        "open" => {
            let h = native(s, i)?;
            remember(s, w, false)?;
            shell::exec("open", &h.native, None)?;
        }
        "parent" => {
            let h = native(s, i)?;
            shell::exec("open", h.path.parent().unwrap_or(&h.path).as_os_str(), None)?;
        }
        "location" => shell::location(&native(s, i)?.path)?,
        "copy" | "name" => {
            s.rows
                .msg(Req::Copy(s.rows.sel.borrow().clone(), id == "name"));
        }
        "export" => {
            if let Some(p) = shell::save_path()? {
                s.rows.msg(Req::Export(p));
            }
        }
        "hide" => hide(s, w)?,
        "escape" if s.config.borrow().escape_to_tray => hide(s, w)?,
        "exit" => {
            tray::signal("quit")?;
            slint::quit_event_loop()?;
        }
        "all" => {
            w.set_plain_selection(false);
            *s.rows.sel.borrow_mut() = Selection {
                all: true,
                ..Default::default()
            };
            s.rows.update_selection();
        }
        "cancel-settings" => {
            setup(w, &s.config.borrow());
            w.set_settings(false);
        }
        "bookmark" => remember(s, w, true)?,
        "rebuild" => {
            tray::signal("rebuild")?;
        }
        "elevate" => {
            tray::signal("fast")?;
        }
        "install-service" | "uninstall-service" => {
            let mode = if id == "elevate" {
                "--indexer"
            } else if id == "install-service" {
                "--install-service"
            } else {
                "--uninstall-service"
            };
            std::thread::spawn(move || {
                if let Err(e) = shell::elevate(mode) {
                    let _ = slint::invoke_from_event_loop(move || error(Err(e)));
                }
            });
        }
        v if v.starts_with("column-") => {
            let n = v[7..].parse::<usize>()?;
            if (1..4).contains(&n) {
                let mut c = s.config.borrow_mut();
                c.columns[n] = !c.columns[n];
                columns(w, &c);
            }
        }
        _ => {}
    }
    Ok(())
}
fn watch_status() -> Result<RecommendedWatcher> {
    let dir = config::home()?;
    fs::create_dir_all(&dir)?;
    let file = dir.join("engine.txt");
    let revision = dir.join("index-update.txt");
    let mut last_revision = fs::read(&revision).ok();
    let mut watch = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(e) = event else { return };
        if matches!(e.kind, notify::EventKind::Access(_)) {
            return;
        }
        if e.paths.contains(&file)
            && let Ok(msg) = fs::read_to_string(&file)
        {
            let _ = slint::invoke_from_event_loop(move || state(|_, w| engine_text(w, &msg)));
        }
        if e.paths.contains(&revision)
            && let Ok(bytes) = fs::read(&revision)
            && last_revision.as_ref() != Some(&bytes)
        {
            last_revision = Some(bytes);
            let _ = slint::invoke_from_event_loop(|| {
                state(|s, w| {
                    if !w.get_query().trim().is_empty() && !w.get_body_enabled() {
                        schedule_refresh(s);
                    }
                })
            });
        }
    })?;
    watch.watch(&dir, RecursiveMode::NonRecursive)?;
    Ok(watch)
}
fn engine_text(w: &MainWindow, v: &str) {
    let msg = if w.get_ko() {
        v.replace(
            "Ready · checking offline changes",
            "검색 가능 · 오프라인 변경 확인 중",
        )
        .replace("Starting NTFS helper", "NTFS 도우미 시작 중")
        .replace("Error:", "오류 ·")
        .replace("Recovering", "복구 중")
        .replace(
            "Global shortcut unavailable",
            "전역 단축키를 등록할 수 없습니다",
        )
        .replace("Ready", "준비")
        .replace("Checking changes", "변경 확인 중")
        .replace("Indexing", "인덱싱 중")
    } else {
        v.into()
    };
    w.set_engine_status(msg.into());
}
pub fn run(bench: Option<String>) -> Result<()> {
    let launch = Instant::now();
    // Select the palette-aware Slint menu before creating UI or worker threads.
    unsafe {
        std::env::set_var("SLINT_NO_MUDA", "1");
    }
    let c = Config::load()?;
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name(c.renderer.clone())
        .select()?;
    // Slint and shell extensions run on the interactive user's main thread.
    unsafe {
        windows::Win32::System::Ole::OleInitialize(None)?;
    }
    if let Some(mode) = &bench {
        ensure!(
            ["exit", "hide", "recreate", "settings", "selection"].contains(&mode.as_str()),
            "Invalid lifecycle mode"
        );
    }
    let _events = if bench.is_none() {
        Some(listen()?)
    } else {
        None
    };
    let passes = if bench.as_deref() == Some("recreate") {
        2
    } else {
        1
    };
    for pass in 0..passes {
        let start = if pass == 0 { launch } else { Instant::now() };
        window(&c, bench.as_deref(), start, pass)?;
        if pass + 1 < passes {
            println!(
                "{}",
                serde_json::json!({"stage":"objects_dropped","process":crate::benchmark::memory()})
            );
            std::thread::sleep(Duration::from_millis(350));
        }
    }
    Ok(())
}
fn window(c: &Config, bench: Option<&str>, start: Instant, pass: usize) -> Result<()> {
    let w = MainWindow::new()?;
    let rows = Rc::new(Rows::new());
    w.set_rows(rows.clone().into());
    setup(&w, &c);
    let s = Rc::new(State {
        ui: w.as_weak(),
        rows,
        config: RefCell::new(c.clone()),
        generation: Cell::new(0),
        cancel: Default::default(),
        debounce: Default::default(),
        refresh_timer: Default::default(),
        searching: Cell::new(false),
        refreshing: Cell::new(false),
        refresh_again: Cell::new(false),
        idle: Default::default(),
        hidden: Cell::new(false),
    });
    STATE.with(|v| *v.borrow_mut() = Some(s.clone()));
    w.on_native_theme(|theme| state(|_, w| native_theme(w, theme)));
    w.on_search(|| state(search));
    w.on_action(|id| state(|s, w| error(act(s, w, &id))));
    w.on_save_config(|| state(|s, w| error(save(s, w))));
    w.on_record_query(|| state(|s, w| error(remember(s, w, false))));
    w.on_select_row(|i, ctrl, shift| {
        state(|s, w| {
            w.set_plain_selection(!ctrl && !shift);
            s.rows.sel.borrow_mut().choose(i as usize, ctrl, shift);
            if ctrl || shift {
                s.rows.update_selection();
            }
        })
    });
    w.on_context(|i| {
        state(|s, w| {
            w.set_current(i);
            error(native(s, i as usize).and_then(|h| shell::context(&h.path, false)))
        })
    });
    w.on_drag(|i| {
        state(|s, _| error(native(s, i as usize).and_then(|h| shell::context(&h.path, true))))
    });
    w.on_sorting(|i| {
        state(|s, w| {
            let col = ["name", "path", "size", "date"][i as usize];
            {
                let mut c = s.config.borrow_mut();
                c.descending = c.sort == col && !c.descending;
                c.sort = col.into();
                columns(w, &c);
            }
            search(s, w);
        })
    });
    w.on_resizing(|i, d| {
        state(|s, w| {
            let mut c = s.config.borrow_mut();
            c.widths[i as usize] = (c.widths[i as usize] + d.round() as i32).clamp(48, 1600);
            let m = w.get_columns();
            if let Some(mut col) = m.row_data(i as usize) {
                col.width = c.widths[i as usize] as f32;
                m.set_row_data(i as usize, col);
            }
        })
    });
    w.window().on_close_requested(|| {
        state(|s, w| {
            if s.config.borrow().close_to_tray {
                error(hide(s, w));
            } else {
                let _ = tray::signal("quit");
                let _ = slint::quit_event_loop();
            }
        });
        slint::CloseRequestResponse::KeepWindowShown
    });
    let _watch = watch_status()?;
    engine_text(
        &w,
        &fs::read_to_string(config::home()?.join("engine.txt")).unwrap_or_default(),
    );
    if let Some([x, y, width, height]) = c.geometry {
        w.window().set_size(slint::PhysicalSize::new(
            width.max(600) as u32,
            height.max(380) as u32,
        ));
        w.window().set_position(slint::PhysicalPosition::new(x, y));
    }
    if bench == Some("selection") {
        w.set_query("report".into());
        let weak = w.as_weak();
        slint::Timer::single_shot(Duration::from_millis(750), move || {
            if let Some(w) = weak.upgrade() {
                use slint::platform::{PointerEventButton, WindowEvent};
                let position = slint::LogicalPosition {
                    x: 60.,
                    y: w.get_results_top() + 13.,
                };
                let button = PointerEventButton::Left;
                w.window()
                    .dispatch_event(WindowEvent::PointerPressed { position, button });
                let row = w.get_current();
                w.window()
                    .dispatch_event(WindowEvent::PointerReleased { position, button });
                let _ = std::fs::write(config::home().unwrap().join("index-update.txt"), "1");
                let weak = w.as_weak();
                slint::Timer::single_shot(Duration::from_millis(1200), move || {
                    if let Some(w) = weak.upgrade() {
                        println!(
                            "{}",
                            serde_json::json!({"first_press":row,"after_update":w.get_current(),"rows":w.get_rows().row_count(),"generation":STATE.with(|s|s.borrow().as_ref().map(|s|s.generation.get()))})
                        );
                        let _ = slint::quit_event_loop();
                    }
                });
            }
        });
    } else if bench == Some("settings") {
        w.set_settings(true);
        w.set_drive_choices(ModelRc::new(VecModel::from(
            (b'A'..=b'Z')
                .map(|letter| DriveChoice {
                    path: format!("{}:\\", char::from(letter)).into(),
                    excluded: false,
                })
                .collect::<Vec<_>>(),
        )));
        let weak = w.as_weak();
        slint::Timer::single_shot(Duration::from_millis(250), move || {
            if let Some(w) = weak.upgrade() {
                let (caption, native_menu) = decoration_state(&w);
                let tabs = (0..5)
                    .map(|tab| {
                        w.set_settings_tab(tab);
                        serde_json::json!({
                            "tab": w.get_settings_tab(),
                            "content_fits": w.get_settings_content_fits(),
                            "footer_visible": w.get_settings_footer_visible(),
                            "actions_aligned": w.get_settings_actions_aligned(),
                        })
                    })
                    .collect::<Vec<_>>();
                println!(
                    "{}",
                    serde_json::json!({
                        "stage": "settings",
                        "tabs": tabs,
                        "rows": w.get_rows().row_count(),
                        "ko": w.get_ko(),
                        "red": w.get_canvas_color().red(),
                        "dark_caption": caption,
                        "native_menu": native_menu,
                        "font": w.get_font_family().as_str(),
                        "font_count": w.get_font_choices().row_count(),
                    })
                );
                let _ = slint::quit_event_loop();
            }
        });
    } else {
        observe(&w, bench, start, pass);
    }
    w.invoke_focus_query();
    search(&s, &w);
    w.show()?;
    let weak = w.as_weak();
    slint::spawn_local(async move {
        use slint::winit_030::WinitWindowAccessor;
        if let Some(w) = weak.upgrade() {
            let _ = w.window().winit_window().await;
            native_theme(&w, w.get_theme());
        }
    })?;
    slint::run_event_loop_until_quit()?;
    let pos = w.window().position();
    let size = w.window().size();
    let mut c = s.config.borrow_mut();
    if !s.hidden.get() && size.width > 0 {
        c.geometry = Some([pos.x, pos.y, size.width as i32, size.height as i32]);
    }
    if bench.is_none() {
        c.save()?;
    }
    s.cancel.borrow().store(true, Ordering::Relaxed);
    s.rows.msg(Req::Stop);
    STATE.with(|v| v.borrow_mut().take());
    Ok(())
}

fn decoration_state(w: &MainWindow) -> (bool, bool) {
    use slint::winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    };
    w.window()
        .with_winit_window(|native| {
            let Ok(handle) = native.window_handle() else {
                return (false, false);
            };
            let RawWindowHandle::Win32(h) = handle.as_raw() else {
                return (false, false);
            };
            let mut caption = 0u32;
            unsafe {
                windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                    h.hwnd.get() as _,
                    20,
                    (&mut caption as *mut u32).cast(),
                    4,
                );
                (
                    caption != 0,
                    !windows_sys::Win32::UI::WindowsAndMessaging::GetMenu(h.hwnd.get() as _)
                        .is_null(),
                )
            }
        })
        .unwrap_or_default()
}
fn native_theme(w: &MainWindow, theme: i32) {
    use slint::winit_030::{WinitWindowAccessor, winit::window::Theme};
    w.window().with_winit_window(|native| {
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let selected = match theme {
            1 => Some(Theme::Light),
            2 => Some(Theme::Dark),
            _ => None,
        };
        native.set_theme(selected);
        if let Ok(handle) = native.window_handle()
            && let RawWindowHandle::Win32(h) = handle.as_raw()
        {
            let dark = i32::from(selected.or_else(|| native.theme()) == Some(Theme::Dark));
            // HWND is borrowed only inside winit's window callback. DWM consumes the BOOL synchronously.
            unsafe {
                windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                    h.hwnd.get() as _,
                    20,
                    (&dark as *const i32).cast(),
                    4,
                );
                let caption: u32 = if dark != 0 { 0x001c1c1c } else { 0xffffffff };
                let text: u32 = if dark != 0 { 0x00eeeeee } else { 0xffffffff };
                for (attribute, value) in [(35, caption), (36, text)] {
                    windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                        h.hwnd.get() as _,
                        attribute,
                        (&value as *const u32).cast(),
                        4,
                    );
                }
            }
        }
    });
}
fn hide(s: &State, w: &MainWindow) -> Result<()> {
    let mut c = s.config.borrow_mut();
    if !s.hidden.replace(true) {
        let p = w.window().position();
        let size = w.window().size();
        if !w.window().is_minimized() {
            c.geometry = Some([p.x, p.y, size.width as i32, size.height as i32]);
        }
    }
    if c.retain_seconds == 0 {
        return Ok(slint::quit_event_loop()?);
    }
    w.hide()?;
    if c.release_maps {
        s.generation.set(s.generation.get() + 1);
        s.cancel.borrow().store(true, Ordering::Release);
        s.debounce.stop();
        s.rows.reset();
    }
    s.idle.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(c.retain_seconds as u64),
        || {
            let _ = slint::quit_event_loop();
        },
    );
    Ok(())
}
fn listen() -> Result<std::thread::JoinHandle<()>> {
    use std::os::windows::io::AsRawHandle;
    let events = ["ui-show", "ui-hide", "ui-quit"]
        .iter()
        .map(|s| tray::create_event(s))
        .collect::<Result<Vec<_>>>()?;
    Ok(std::thread::spawn(move || {
        let handles = events
            .iter()
            .map(AsRawHandle::as_raw_handle)
            .collect::<Vec<_>>();
        loop {
            // Auto-reset events have owner-only DACLs. No paths or command strings cross the process boundary.
            let i = unsafe {
                windows_sys::Win32::System::Threading::WaitForMultipleObjects(
                    3,
                    handles.as_ptr(),
                    0,
                    u32::MAX,
                )
            };
            if i > 2 {
                break;
            }
            if slint::invoke_from_event_loop(move || {
                state(|s, w| match i {
                    0 => {
                        s.idle.stop();
                        if s.hidden.replace(false) {
                            w.set_query("".into());
                            w.set_body_query("".into());
                            let _ = w.show();
                            search(s, w);
                        }
                        w.window().set_minimized(false);
                        w.invoke_focus_query();
                    }
                    1 => error(hide(s, w)),
                    _ => {
                        let _ = slint::quit_event_loop();
                    }
                })
            })
            .is_err()
                || i == 2
            {
                break;
            }
        }
    }))
}
fn observe(w: &MainWindow, bench: Option<&str>, start: Instant, pass: usize) {
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
    let mode = bench.map(str::to_owned);
    let trace = std::env::var_os("RSEEKLITE_BENCH_TRACE").map(PathBuf::from);
    let mut first_frame = true;
    let measured = Rc::new(Cell::new(0u32));
    let since = Rc::new(Cell::new(start));
    let weak = w.as_weak();
    w.window().on_winit_window_event(move|window,event|{
        if matches!(event,WindowEvent::Resized(_)) && window.is_minimized() && mode.is_none(){slint::Timer::single_shot(Duration::ZERO,||state(|s,w|error(hide(s,w))));}
        if matches!(event,WindowEvent::RedrawRequested) && (mode.is_some()||trace.is_some()){
            let page_ready=STATE.with(|s|s.borrow().as_ref().is_some_and(|s|s.rows.selected(0).is_some()));
            let first=std::mem::take(&mut first_frame);
            if first || page_ready{
                let (weak,mode,trace,measured,since)=(weak.clone(),mode.clone(),trace.clone(),measured.clone(),since.clone());
                // A zero-delay callback runs after winit dispatches this redraw to the Slint renderer.
                slint::Timer::single_shot(Duration::ZERO,move||{
                    let Some(w)=weak.upgrade()else{return};let frames=measured.get();
                    let report=|label:&str,t:Instant|{let item=serde_json::json!({"stage":label,"pass":pass,"language":if w.get_ko(){"ko"}else{"en"},"canvas_red":w.get_canvas_color().red(),"name_header":w.get_columns().row_data(0).map(|c|c.label.to_string()),"ms":t.elapsed().as_secs_f64()*1000.,"process":crate::benchmark::memory()});
                        if mode.is_some(){println!("{item}");}if let Some(p)=&trace && let Ok(mut f)=fs::OpenOptions::new().create(true).append(true).open(p){let _=writeln!(f,"{item}");}};
                    if first{report("window_frame",start);if mode.is_some(){w.set_query("report".into());w.invoke_search();}}
                    if !page_ready{return}
                    if frames==0{report("first_result_frame",start);}
                    if mode.is_none(){if frames==0{measured.set(1);}return}
                    if frames>=22{return}
                    measured.set(frames+1);
                    if frames==0{since.set(Instant::now());}
                    if frames<20{w.window().request_redraw();return}
                    if frames==20{report("20_redraws",since.get());}
                    if frames==20 && mode.as_deref()==Some("hide"){
                        let _=w.hide();let w=w.as_weak();let clock=since.clone();
                        slint::Timer::single_shot(Duration::from_millis(350),move||if let Some(w)=w.upgrade(){println!("{}",serde_json::json!({"stage":"hidden","process":crate::benchmark::memory()}));clock.set(Instant::now());let _=w.show();});return
                    }
                    if frames==21{report("reshown_frame",since.get());}
                    let _=slint::quit_event_loop();
                });
            }
        }
        EventResult::Propagate
    });
}
