use crate::{
    Column, DriveChoice, FileRow, FolderChoice, MainWindow, StickyPreview,
    config::{self, Config, SavedFilter, SearchPreset, TRAY_RELEASE_SECONDS},
    content::{self, LineLimits, LineMatches},
    index, mcp, ntfs,
    search::{self, ContentSearch, FileFilter, Hit, Options},
    search_cache::{Cache, Names, Query, View},
    shell, tray,
};
use anyhow::{Context, Result, ensure};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::Connection;
use slint::{
    ComponentHandle, Image, Model, ModelNotify, ModelRc, ModelTracker, Rgba8Pixel,
    SharedPixelBuffer, SharedString, StyledText, VecModel,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File},
    hash::{Hash, Hasher},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    ops::Range,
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
const SORT_COLUMNS: [&str; 4] = ["name", "path", "size", "date"];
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
    Sort(SortRequest),
    ReplaceOrder(ResultSpool, SortOrder, u64),
    Stop,
}
#[derive(Clone, Copy)]
struct SortOrder {
    column: &'static str,
    descending: bool,
}
struct SortRequest {
    order: SortOrder,
    visible_rows: usize,
    cancel: Arc<AtomicBool>,
}
struct ResultSpool {
    file: File,
    temp: tempfile::NamedTempFile,
}
impl ResultSpool {
    fn new(scratch: &Path) -> Result<Self> {
        let temp = config::temp_file(scratch)?;
        // Windows positional reads can move the file cursor. Reopen for an independent cursor.
        let file = temp.reopen()?;
        Ok(Self { file, temp })
    }

    fn reverse(
        &self,
        mut remaining: usize,
        cancel: &AtomicBool,
        mut emit: impl FnMut(i64) -> Result<()>,
    ) -> Result<()> {
        let mut input = self.temp.reopen()?;
        let mut block = [0; 8192];
        while remaining > 0 {
            ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
            let items = remaining.min(block.len() / 8);
            remaining -= items;
            input.seek(SeekFrom::Start(remaining as u64 * 8))?;
            let bytes = &mut block[..items * 8];
            input.read_exact(bytes)?;
            for id in bytes.as_chunks::<8>().0.iter().rev() {
                emit(i64::from_le_bytes(*id))?;
            }
        }
        Ok(())
    }
}
struct Data {
    hit: Hit,
    pixels: Option<Arc<Vec<u8>>>,
}

struct Expanded {
    id: i64,
    file: Option<usize>,
    visual: usize,
    lines: Vec<SharedString>,
    directory: bool,
    cancel: Arc<AtomicBool>,
}

impl Drop for Expanded {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Previews {
    entries: Vec<Expanded>,
    all: bool,
}

enum PreviewRow {
    File,
    Waiting,
    Line(SharedString),
}

impl Previews {
    fn stride(&self) -> usize {
        1 + usize::from(self.all)
    }

    fn layout(&mut self) {
        self.entries
            .sort_by_key(|item| item.file.unwrap_or(usize::MAX));
        let stride = self.stride();
        let (mut file_base, mut visual_base) = (0, 0);
        for item in &mut self.entries {
            if let Some(file) = item.file {
                item.visual = visual_base + (file - file_base) * stride;
                file_base = file + 1;
                visual_base = item.visual + 1 + item.lines.len();
            } else {
                item.visual = usize::MAX;
            }
        }
    }

    fn entry(&self, file: usize) -> std::result::Result<usize, usize> {
        self.entries
            .binary_search_by_key(&file, |item| item.file.unwrap_or(usize::MAX))
    }

    fn expanded(&self, file: usize) -> bool {
        self.entry(file)
            .map_or(self.all, |at| !self.entries[at].lines.is_empty())
    }

    fn visual_row(&self, file: usize) -> usize {
        let at = self.entry(file).unwrap_or_else(|at| at);
        let (file_base, visual_base) = self.entries[..at].last().map_or((0, 0), |item| {
            (item.file.unwrap() + 1, item.visual + 1 + item.lines.len())
        });
        visual_base + (file - file_base) * self.stride()
    }

    fn file_row(&self, visual: usize) -> (usize, PreviewRow) {
        let previous = self.entries.partition_point(|item| item.visual < visual);
        let (mut file_base, mut visual_base) = (0, 0);
        if let Some(item) = self.entries[..previous].last() {
            let offset = visual - item.visual - 1;
            if let Some(line) = item.lines.get(offset) {
                return (item.file.unwrap(), PreviewRow::Line(line.clone()));
            }
            file_base = item.file.unwrap() + 1;
            visual_base = item.visual + 1 + item.lines.len();
        }
        let offset = visual - visual_base;
        let stride = self.stride();
        let kind = if offset % stride == 0 {
            PreviewRow::File
        } else {
            PreviewRow::Waiting
        };
        (file_base + offset / stride, kind)
    }

    fn attach_page(&mut self, start: usize, values: &[(Hit, FileRow)]) -> bool {
        let mut changed = false;
        for item in self.entries.iter_mut().filter(|item| item.file.is_none()) {
            if let Some(offset) = values.iter().position(|(hit, _)| hit.id == item.id) {
                item.file = Some(start + offset);
                changed = true;
            }
        }
        if self.all {
            for (offset, (hit, _)) in values
                .iter()
                .enumerate()
                .filter(|(_, (hit, _))| hit.directory)
            {
                if self.entries.iter().all(|item| item.id != hit.id) {
                    self.entries.push(Expanded {
                        id: hit.id,
                        file: Some(start + offset),
                        visual: 0,
                        lines: Vec::new(),
                        directory: true,
                        cancel: Arc::default(),
                    });
                    changed = true;
                }
            }
        }
        changed
    }
}

struct Rows {
    notify: ModelNotify,
    count: Cell<usize>,
    fingerprint: Cell<Option<u64>>,
    pages: RefCell<HashMap<usize, Vec<(Hit, FileRow)>>>,
    waiting: RefCell<HashSet<usize>>,
    sel: RefCell<Selection>,
    send: RefCell<Option<Sender<Req>>>,
    previews: RefCell<Previews>,
    preview_enabled: Cell<bool>,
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
            previews: Default::default(),
            preview_enabled: Cell::new(false),
        }
    }
    fn msg(&self, r: Req) {
        if let Some(tx) = self.send.borrow().as_ref() {
            tx.send(r).ok();
        }
    }
    fn stop_worker(&self) {
        if let Some(tx) = self.send.take() {
            tx.send(Req::Stop).ok();
        }
    }
    fn reset(&self) {
        self.stop_worker();
        self.count.set(0);
        self.fingerprint.set(None);
        self.pages.borrow_mut().clear();
        self.waiting.borrow_mut().clear();
        *self.sel.borrow_mut() = Default::default();
        self.preview_enabled.set(false);
        self.previews.take();
        self.notify.reset();
    }
    fn disable_previews(&self) {
        let enabled = self.preview_enabled.replace(false);
        self.previews.take();
        if enabled {
            self.notify.reset();
        }
    }
    fn size(&self, n: usize) {
        let old = self.count.replace(n);
        if n > old {
            let start = self.visual_row(old);
            self.notify.row_added(start, self.visual_row(n) - start);
        }
    }
    fn page(&self, start: usize, items: Vec<Data>) {
        let (changed, attached) = self.cache_page(start, items);
        if attached {
            self.notify.reset();
            return;
        }
        for i in changed {
            self.notify.row_changed(self.visual_row(i))
        }
    }
    fn cache_page(&self, start: usize, items: Vec<Data>) -> (Range<usize>, bool) {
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
                    ..Default::default()
                };
                (h, row)
            })
            .collect::<Vec<_>>();
        let n = values.len();
        let mut previews = self.previews.borrow_mut();
        let attached = previews.attach_page(start, &values);
        if attached {
            previews.layout();
        }
        {
            let mut pages = self.pages.borrow_mut();
            if pages.len() >= 12 && !pages.contains_key(&start) {
                let key = *pages.keys().max_by_key(|k| k.abs_diff(start)).unwrap();
                pages.remove(&key);
            }
            pages.insert(start, values);
        }
        (start..start + n, attached)
    }
    fn replace_results(
        &self,
        count: usize,
        fingerprint: Option<u64>,
        pages: Vec<(usize, Vec<Data>)>,
    ) {
        self.count.set(count);
        self.fingerprint.set(fingerprint);
        self.pages.borrow_mut().clear();
        self.waiting.borrow_mut().clear();
        *self.sel.borrow_mut() = Default::default();
        {
            let mut previews = self.previews.borrow_mut();
            for item in &mut previews.entries {
                item.file = None;
            }
            previews.layout();
        }
        for (start, items) in pages.into_iter().rev() {
            self.cache_page(start, items);
        }
        self.notify.reset();
    }
    fn update_selection(&self) {
        let pages = self.pages.borrow();
        for (&first, rows) in pages.iter() {
            for index in first..first + rows.len() {
                self.notify.row_changed(self.visual_row(index));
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

    fn visual_row(&self, file: usize) -> usize {
        self.previews.borrow().visual_row(file)
    }

    fn has_expanded_previews(&self) -> bool {
        let count = self.count.get();
        let previews = self.previews.borrow();
        // Sorting can detach an expanded file until its new result page loads.
        count > 0
            && (previews.visual_row(count) > count
                || previews
                    .entries
                    .iter()
                    .rev()
                    .take_while(|item| item.file.is_none())
                    .any(|item| !item.lines.is_empty()))
    }

    fn sticky_preview(&self, visual: usize) -> StickyPreview {
        let previews = self.previews.borrow();
        let (file, _) = previews.file_row(visual);
        if file >= self.count.get() || !previews.expanded(file) {
            return StickyPreview::default();
        }
        let first = previews.visual_row(file);
        let next = previews.visual_row(file + 1);
        drop(previews);
        StickyPreview {
            row: self.row_data(first).unwrap_or_default(),
            first: first as i32,
            next: next as i32,
        }
    }

    fn request_page(&self, file: usize) {
        let start = file / PAGE * PAGE;
        if self.waiting.borrow_mut().insert(start) {
            self.msg(Req::Page(start));
        }
    }

    fn set_all_previews(&self, expand: bool) {
        let mut previews = self.previews.borrow_mut();
        previews.all = expand;
        if expand {
            previews
                .entries
                .retain(|item| item.directory || !item.lines.is_empty());
            for (&start, page) in self.pages.borrow().iter() {
                previews.attach_page(start, page);
            }
            previews.layout();
        } else {
            previews.entries.clear();
        }
        drop(previews);
        self.notify.reset();
    }

    fn open_preview(&self, file: usize, id: i64, loading: SharedString) -> Arc<AtomicBool> {
        let mut previews = self.previews.borrow_mut();
        let visual = previews.visual_row(file);
        let previous = previews.entry(file);
        let had_placeholder = previews.all && previous.is_err();
        let cancel = Arc::default();
        let item = Expanded {
            id,
            file: Some(file),
            visual,
            lines: vec![loading],
            directory: false,
            cancel: Arc::clone(&cancel),
        };
        match previous {
            Ok(at) => previews.entries[at] = item,
            Err(at) => previews.entries.insert(at, item),
        }
        previews.layout();
        drop(previews);
        self.notify.row_changed(visual);
        if had_placeholder {
            self.notify.row_changed(visual + 1);
        } else {
            self.notify.row_added(visual + 1, 1);
        }
        cancel
    }

    fn toggle_preview(
        &self,
        file: usize,
        id: i64,
        loading: SharedString,
    ) -> Option<Arc<AtomicBool>> {
        if !self.previews.borrow().expanded(file) {
            return Some(self.open_preview(file, id, loading));
        }
        let mut previews = self.previews.borrow_mut();
        let visual = previews.visual_row(file);
        let count = previews
            .entry(file)
            .ok()
            .map_or(1, |at| previews.entries.remove(at).lines.len());
        if previews.all {
            previews.entries.push(Expanded {
                id,
                file: Some(file),
                visual,
                lines: Vec::new(),
                directory: false,
                cancel: Arc::default(),
            });
        }
        previews.layout();
        drop(previews);
        self.notify.row_changed(visual);
        self.notify.row_removed(visual + 1, count);
        None
    }

    fn finish_preview(&self, id: i64, cancel: &Arc<AtomicBool>, lines: Vec<SharedString>) {
        let mut previews = self.previews.borrow_mut();
        let Some(item) = previews
            .entries
            .iter_mut()
            .find(|item| item.id == id && Arc::ptr_eq(&item.cancel, cancel))
        else {
            return;
        };
        let visual = item.file.map(|_| item.visual);
        let count = lines.len();
        item.lines = lines;
        previews.layout();
        drop(previews);
        if let Some(visual) = visual {
            if count > 1 {
                self.notify.row_added(visual + 2, count - 1);
            }
            self.notify.row_changed(visual + 1);
        }
    }
}
impl Model for Rows {
    type Data = FileRow;
    fn row_count(&self) -> usize {
        self.visual_row(self.count.get())
    }
    fn row_data(&self, i: usize) -> Option<FileRow> {
        let (i, preview) = self.previews.borrow().file_row(i);
        if i >= self.count.get() {
            return None;
        }
        if let PreviewRow::Line(text) = preview {
            return Some(FileRow {
                preview: true,
                preview_text: text,
                ..Default::default()
            });
        }
        if matches!(preview, PreviewRow::Waiting) {
            return Some(FileRow {
                preview: true,
                ..Default::default()
            });
        }
        let start = i / PAGE * PAGE;
        if let Some((hit, row)) = self
            .pages
            .borrow()
            .get(&start)
            .and_then(|v| v.get(i % PAGE))
        {
            let mut r = row.clone();
            r.selected = self.sel.borrow().has(i);
            r.file_index = i as i32;
            r.expandable = self.preview_enabled.get() && !hit.directory;
            if r.expandable {
                r.expanded = self.previews.borrow().expanded(i);
            }
            return Some(r);
        }
        self.request_page(i);
        Some(FileRow {
            file_index: i as i32,
            ..Default::default()
        })
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}
struct State {
    ui: slint::Weak<MainWindow>,
    rows: Rc<Rows>,
    config: RefCell<Config>,
    search_folder: RefCell<Option<PathBuf>>,
    cache: RefCell<Option<Arc<Cache>>>,
    result_view: RefCell<Option<ResultView>>,
    generation: Cell<u64>,
    cancel: RefCell<Arc<AtomicBool>>,
    preview_filters: RefCell<Arc<[content::Filter]>>,
    preview_timer: slint::Timer,
    preview_workers: Cell<usize>,
    debounce: slint::Timer,
    history_timer: slint::Timer,
    pending_history: RefCell<Option<SharedString>>,
    refresh_timer: slint::Timer,
    searching: Cell<bool>,
    refreshing: RefCell<Option<Arc<AtomicBool>>>,
    sorting: RefCell<Option<Arc<AtomicBool>>>,
    pending_sort: Cell<Option<SortOrder>>,
    refresh_again: Cell<bool>,
    idle: slint::Timer,
    release: slint::Timer,
    hidden: Cell<bool>,
}

fn clear_cache(s: &State) {
    if let Some(cache) = s.cache.take() {
        cache.stop();
    }
}

fn warm_index(s: &State) {
    let config = s.config.borrow();
    let Ok(path) = index::active(&config) else {
        clear_cache(s);
        if let Some(w) = s.ui.upgrade() {
            w.set_indexed_count(SharedString::default());
        }
        return;
    };
    if !s
        .cache
        .borrow()
        .as_ref()
        .is_some_and(|cache| cache.path == path)
    {
        clear_cache(s);
        if let Some(w) = s.ui.upgrade() {
            w.set_indexed_count(SharedString::default());
        }
        s.cache.replace(Some(Cache::new(path)));
    }
    if let Some(cache) = s.cache.borrow().as_ref() {
        cache.warm(config.clone(), report_indexed_count);
    }
}

fn report_indexed_count(cache: &Arc<Cache>, count: u64, db: &Connection) {
    let has_checkpoint = db
        .query_row("SELECT EXISTS(SELECT 1 FROM volume)", [], |row| row.get(0))
        .unwrap_or(false);
    let cache = Arc::downgrade(cache);
    let _ = slint::invoke_from_event_loop(move || {
        state(|s, w| {
            if let Some(cache) = cache.upgrade()
                && s.cache
                    .borrow()
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(&cache, current))
            {
                let digits = count.to_string();
                let mut formatted = String::new();
                for (i, digit) in digits.chars().enumerate() {
                    if i > 0 && (digits.len() - i).is_multiple_of(3) {
                        formatted.push(',');
                    }
                    formatted.push(digit);
                }
                w.set_has_usn_checkpoint(has_checkpoint);
                w.set_indexed_count(formatted.into());
            }
        })
    });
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
            "Enter extensions separated by semicolons",
            "확장자를 세미콜론으로 구분해 입력하세요 (예: txt;md;log)",
        ),
        (
            "Use absolute indexing paths",
            "검색 대상과 제외 경로는 절대 경로로 입력하세요",
        ),
        (
            "Enter absolute paths or separate folder and file names",
            "제외 항목은 절대 경로 또는 폴더·파일 이름으로 입력하세요",
        ),
        (
            "Index folder requires a Unicode path",
            "색인 저장 폴더는 유니코드 경로만 사용할 수 있습니다",
        ),
        ("Index path must be absolute", "색인 저장 폴더는 절대 경로를 사용하세요"),
        ("Index folder does not exist", "색인 저장 폴더를 찾을 수 없습니다"),
        (
            "Could not update the File Explorer context menu",
            "탐색기 우클릭 메뉴를 변경할 수 없습니다",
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
    read_result_bytes(file, i, &mut bytes)?;
    Ok(i64::from_le_bytes(bytes))
}

fn read_result_bytes(file: &File, start: usize, bytes: &mut [u8]) -> Result<()> {
    let mut pos = 0;
    while pos < bytes.len() {
        let n = file.seek_read(&mut bytes[pos..], (start as u64) * 8 + pos as u64)?;
        ensure!(n > 0, "Incomplete result page");
        pos += n;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn filtering_replaces_the_result_count_and_first_page() {
    let data = |id, name: &str| Data {
        hit: Hit {
            id,
            name: name.into(),
            path: name.into(),
            directory: false,
            size: None,
            modified: None,
            native: name.into(),
        },
        pixels: None,
    };
    let rows = Rows::new();
    rows.size(2);
    rows.page(0, vec![data(1, "notes.txt"), data(2, "report.docx")]);
    rows.sel.borrow_mut().choose(0, false, false);

    rows.stop_worker();
    assert_eq!(rows.row_count(), 2);
    assert_eq!(rows.row_data(0).unwrap().name, "notes.txt");

    rows.replace_results(1, None, vec![(0, vec![data(2, "report.docx")])]);
    assert_eq!(rows.row_count(), 1);
    let first = rows.row_data(0).unwrap();
    assert_eq!(first.name, "report.docx");
    assert!(!first.selected);
    assert!(rows.row_data(1).is_none());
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
    let mut bytes = [0; PAGE * 8];
    read_result_bytes(&reader, PAGE + 3, &mut bytes).unwrap();
    let ids: Vec<_> = bytes.as_chunks::<8>().0.iter().map(|&id| i64::from_le_bytes(id)).collect();
    assert_eq!(ids, (PAGE as i64 + 3..2 * PAGE as i64 + 3).collect::<Vec<_>>());
}

#[cfg(test)]
#[test]
fn matching_lines_expand_without_changing_file_selection_and_follow_reordered_files() {
    let rows = Rows::new();
    let data = |id, name: &str| Data {
        hit: Hit {
            id,
            name: name.into(),
            path: name.into(),
            directory: false,
            size: None,
            modified: None,
            native: name.into(),
        },
        pixels: None,
    };
    rows.preview_enabled.set(true);
    rows.size(2);
    rows.page(0, vec![data(1, "first.txt"), data(2, "second.txt")]);
    assert!(!rows.row_data(0).unwrap().expanded);
    assert!(!rows.has_expanded_previews());
    let first = rows.toggle_preview(0, 1, "Loading".into()).unwrap();
    assert!(rows.has_expanded_previews());
    let second = rows.toggle_preview(1, 2, "Loading".into()).unwrap();
    rows.finish_preview(1, &first, vec!["1: first".into(), "9: other".into()]);
    assert_eq!(rows.row_count(), 5);
    assert_eq!(rows.visual_row(1), 3);
    assert_eq!(rows.row_data(2).unwrap().preview_text, "9: other");
    assert_eq!(rows.row_data(3).unwrap().file_index, 1);
    assert_eq!(rows.selected(1).unwrap().name, "second.txt");

    rows.replace_results(
        2,
        None,
        vec![(0, vec![data(2, "second.txt"), data(1, "first.txt")])],
    );
    rows.finish_preview(2, &second, vec!["7: second".into()]);
    assert_eq!(rows.row_data(1).unwrap().preview_text, "7: second");
    assert_eq!(rows.row_data(4).unwrap().preview_text, "9: other");
    assert!(rows.toggle_preview(0, 2, "Loading".into()).is_none());
    assert!(second.load(Ordering::Relaxed));
    assert_eq!(rows.row_count(), 4);
    assert_eq!(rows.visual_row(1), 1);
    assert!(rows.has_expanded_previews());
    rows.replace_results(2, None, vec![(0, vec![data(2, "second.txt")])]);
    assert_eq!(rows.row_count(), 2);
    assert!(rows.has_expanded_previews());
    rows.page(0, vec![data(2, "second.txt"), data(1, "first.txt")]);
    assert!(rows.toggle_preview(1, 1, "Loading".into()).is_none());
    assert!(!rows.has_expanded_previews());
    rows.reset();
    assert!(first.load(Ordering::Relaxed));
}

#[cfg(test)]
#[test]
fn bulk_preview_uses_placeholders_and_sticks_to_the_current_file_group() {
    let data = |id, name: &str, directory| Data {
        hit: Hit {
            id,
            name: name.into(),
            path: name.into(),
            directory,
            size: None,
            modified: None,
            native: name.into(),
        },
        pixels: None,
    };
    let rows = Rows::new();
    rows.preview_enabled.set(true);
    rows.size(100_000);
    rows.page(
        0,
        vec![
            data(1, "alpha.txt", false),
            data(2, "folder", true),
            data(3, "beta.txt", false),
        ],
    );
    rows.set_all_previews(true);
    assert_eq!(rows.row_count(), 199_999);
    assert!(rows.has_expanded_previews());
    assert_eq!(rows.previews.borrow().entries.len(), 1);
    assert!(matches!(
        rows.previews.borrow().file_row(1),
        (0, PreviewRow::Waiting)
    ));
    assert!(matches!(
        rows.previews.borrow().file_row(199_998),
        (99_999, PreviewRow::Waiting)
    ));
    assert!(!rows.row_data(2).unwrap().expandable);

    let first = rows.open_preview(0, 1, "Loading".into());
    assert_eq!(rows.row_count(), 199_999);
    rows.finish_preview(1, &first, vec!["2: first".into(), "5: last".into()]);
    for visual in 0..=2 {
        let sticky = rows.sticky_preview(visual);
        assert_eq!(sticky.row.name, "alpha.txt");
        assert_eq!((sticky.first, sticky.next), (0, 3));
    }
    assert!(!rows.sticky_preview(3).row.expanded);
    assert_eq!(rows.sticky_preview(5).row.name, "beta.txt");
    assert_eq!(rows.selected(2).unwrap().name, "beta.txt");

    assert!(rows.toggle_preview(2, 3, "Loading".into()).is_none());
    assert!(!rows.row_data(4).unwrap().expanded);
    rows.set_all_previews(true);
    assert_eq!(rows.sticky_preview(5).row.name, "beta.txt");
    let second = rows.open_preview(2, 3, "Loading".into());
    rows.set_all_previews(false);
    assert!(second.load(Ordering::Relaxed));
    assert_eq!(rows.row_count(), 100_000);
    assert!(!rows.sticky_preview(0).row.expanded);
    assert!(!rows.has_expanded_previews());

    rows.replace_results(
        2,
        None,
        vec![(0, vec![data(1, "alpha.txt", false), data(2, "folder", true)])],
    );
    rows.set_all_previews(true);
    assert!(rows.has_expanded_previews());
    assert!(rows.toggle_preview(0, 1, "Loading".into()).is_none());
    assert!(!rows.has_expanded_previews());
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
    let count = n.saturating_sub(start).min(PAGE);
    let mut data = Vec::with_capacity(count);
    let mut bytes = [0; PAGE * 8];
    let bytes = &mut bytes[..count * 8];
    read_result_bytes(file, start, bytes)?;
    let mut parents = HashMap::new();
    for &encoded in bytes.as_chunks::<8>().0 {
        let hit = search::page_hit(db, i64::from_le_bytes(encoded), &mut parents)?;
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
    post(generation, move |s, w| {
        keep_preview_scroll(s, w, || s.rows.page(start, data));
        schedule_visible_previews(s);
    });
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
        Req::Sort(_) | Req::ReplaceOrder(..) => unreachable!("Handled by the result worker"),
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
            let mut tmp = config::temp_file(parent)?;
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
    previous: Option<ResultView>,
}

#[derive(Clone)]
struct ResultView {
    path: PathBuf,
    view: View,
    date_anchor: Option<chrono::NaiveDate>,
}

enum ResultUpdate {
    Stream,
    Filter(Sender<Req>),
    Refresh(Refresh),
}

fn show_filtered_results(
    s: &State,
    w: &MainWindow,
    sender: Sender<Req>,
    n: usize,
    first: Vec<Data>,
) {
    s.rows.send.replace(Some(sender));
    set_preview_controls(s, w, !s.preview_filters.borrow().is_empty());
    w.set_current(-1);
    s.rows.replace_results(n, None, vec![(0, first)]);
    if let Some(order) = s.pending_sort.take() {
        request_sort(s, w, order);
    }
    w.invoke_scroll_results_to_top();
    schedule_visible_previews(s);
}

struct SortedResults {
    spool: ResultSpool,
    fingerprint: u64,
    pages: Vec<(usize, Vec<Data>)>,
}

fn sort_results(
    db: &Connection,
    spool: &ResultSpool,
    n: usize,
    request: &SortRequest,
    ids_loaded: &mut bool,
    icons: &mut Icons,
    reverse: bool,
) -> Result<SortedResults> {
    if !reverse && !*ids_loaded {
        db.execute_batch(
            "DROP TABLE IF EXISTS temp.result_ids; CREATE TEMP TABLE result_ids (id INTEGER NOT NULL);",
        )?;
        let mut insert = db.prepare("INSERT INTO result_ids (id) VALUES (?1)")?;
        let mut input = BufReader::new(spool.temp.reopen()?);
        for _ in 0..n {
            ensure!(!request.cancel.load(Ordering::Relaxed), "Cancelled");
            let mut bytes = [0; 8];
            input.read_exact(&mut bytes)?;
            insert.execute([i64::from_le_bytes(bytes)])?;
        }
        *ids_loaded = true;
    }

    ensure!(!request.cancel.load(Ordering::Relaxed), "Cancelled");
    let scratch = spool
        .temp
        .path()
        .parent()
        .context("No result spool directory")?;
    let sorted = ResultSpool::new(scratch)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut out = BufWriter::new(sorted.temp.as_file());
    let emit = |id: i64| {
        id.hash(&mut hasher);
        out.write_all(&id.to_le_bytes())?;
        Ok(())
    };
    if reverse {
        spool.reverse(n, &request.cancel, emit)?;
    } else {
        let cancel = request.cancel.clone();
        db.progress_handler(1024, Some(move || cancel.load(Ordering::Relaxed)));
        search::order_results(db, request.order.column, request.order.descending, emit)?;
    }
    out.flush()?;
    drop(out);
    let pages = (0..n.min(request.visible_rows.max(PAGE)))
        .step_by(PAGE)
        .map(|start| Ok((start, load_page(db, &sorted.file, start, n, icons)?)))
        .collect::<Result<_>>()?;
    Ok(SortedResults {
        spool: sorted,
        fingerprint: hasher.finish(),
        pages,
    })
}

#[cfg(test)]
#[test]
fn sorting_replaces_loaded_pages_with_the_same_matches() {
    use std::ffi::OsStr;

    let scratch = tempfile::tempdir().unwrap();
    let index_path = scratch.path().join("index.db");
    let db = Connection::open(&index_path).unwrap();
    index::schema(&db).unwrap();
    let roots = ["C:\\Batch A", "C:\\Batch B"]
        .map(|name| index::upsert(&db, 0, OsStr::new(name), 16, None, None, None).unwrap());
    db.execute_batch("BEGIN").unwrap();
    for i in 0..1100 {
        index::upsert(
            &db,
            roots[i % 2],
            OsStr::new(&format!("hit-{i:04}.txt")),
            0,
            (i % 17 != 0).then_some(i as i64 / 2),
            Some(1100 - i as i64),
            None,
        )
        .unwrap();
    }
    index::upsert(
        &db,
        roots[0],
        OsStr::new("unmatched.md"),
        0,
        None,
        None,
        None,
    )
    .unwrap();
    db.execute_batch("COMMIT").unwrap();
    drop(db);
    let db = Connection::open_with_flags(&index_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    db.execute_batch("PRAGMA temp_store=FILE; BEGIN").unwrap();
    let matches = |sort: &str, desc| {
        let opt = Options {
            sort: sort.into(),
            desc,
            ..Default::default()
        };
        let plan = search::plan(&db, "ext:txt", &opt, None).unwrap();
        let mut ids = Vec::new();
        search::stream(&db, &plan, Default::default(), |id| {
            ids.push(id);
            Ok(())
        })
        .unwrap();
        ids
    };
    let initial = matches("name", false);
    let mut spool = ResultSpool::new(scratch.path()).unwrap();
    let mut out = BufWriter::new(spool.temp.as_file());
    for id in &initial {
        out.write_all(&id.to_le_bytes()).unwrap();
    }
    out.flush().unwrap();
    drop(out);
    let rows = Rows::new();
    let n = initial.len();
    rows.size(n);
    let mut icons = Icons {
        map: HashMap::from([(("txt".into(), false), None)]),
        limit: 1,
    };
    rows.page(0, load_page(&db, &spool.file, 0, n, &mut icons).unwrap());
    assert_eq!(rows.selected(0).unwrap().id, initial[0]);
    let mut ids_loaded = false;
    for (column, descending, reverse) in [
        ("name", true, true),
        ("path", false, false),
        ("size", true, false),
        ("size", false, true),
        ("date", true, false),
    ] {
        let expected = matches(column, descending);
        let request = SortRequest {
            order: SortOrder { column, descending },
            visible_rows: PAGE + 1,
            cancel: Default::default(),
        };
        let sorted = sort_results(
            &db,
            &spool,
            n,
            &request,
            &mut ids_loaded,
            &mut icons,
            reverse,
        )
        .unwrap();
        assert!(!db.is_autocommit());
        for (i, id) in expected.iter().enumerate() {
            assert_eq!(id_at(&sorted.spool.file, i).unwrap(), *id);
        }
        rows.replace_results(n, Some(sorted.fingerprint), sorted.pages);
        assert_eq!(rows.row_count(), n);
        assert_eq!(rows.selected(0).unwrap().id, expected[0]);
        assert_eq!(rows.selected(PAGE).unwrap().id, expected[PAGE]);
        spool = sorted.spool;
    }
}

fn finish_sort(s: &State) {
    s.sorting.take();
    if s.refresh_again.replace(false) {
        schedule_refresh(s);
    }
}

fn request_sort(s: &State, w: &MainWindow, order: SortOrder) {
    cancel_work(&s.sorting);
    let sender = s.rows.send.borrow();
    let Some(tx) = sender.as_ref() else {
        s.pending_sort.set(s.searching.get().then_some(order));
        return;
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let req = Req::Sort(SortRequest {
        order,
        visible_rows: w.get_visible_result_rows().max(1) as usize,
        cancel: cancel.clone(),
    });
    if tx.send(req).is_ok() {
        s.sorting.replace(Some(cancel));
        if cancel_work(&s.refreshing) || s.refresh_timer.running() {
            s.refresh_again.set(true);
        }
        s.refresh_timer.stop();
    }
}

fn cancel_work(slot: &RefCell<Option<Arc<AtomicBool>>>) -> bool {
    if let Some(cancel) = slot.take() {
        cancel.store(true, Ordering::Relaxed);
        return true;
    }
    false
}

fn search_ids(
    db: &Connection,
    query: &str,
    options: &Options,
    cancel: &Arc<AtomicBool>,
    cache: Option<&Arc<Cache>>,
    parsed: Option<&Query>,
    mut emit: impl FnMut(Option<i64>) -> Result<()>,
) -> Result<(u64, Option<ResultView>)> {
    let eligible = cache.zip(parsed);
    let mut ready = None;
    if let Some((cache, parsed)) = eligible {
        let publication = cache.publication();
        if let Some(view) = cache.begin(db)? {
            if view.stream(db, parsed, options, cancel, PAGE, None, |id| emit(Some(id)))? {
                return Ok((0, Some(ResultView {
                    path: cache.path.clone(),
                    view,
                    date_anchor: parsed.date_anchor,
                })));
            }
        } else {
            let cache = cache.clone();
            ready = Some(
                Box::new(move || cache.publication() != publication) as Box<dyn Fn() -> bool + Send>
            );
        }
    } else {
        db.execute_batch("BEGIN")?;
    }

    let plan = search::plan_cancellable(db, query, options, None, cancel)?;
    match search::stream_until_ready(
        db, &plan, cancel.clone(), ready, options.content.is_some(), &mut emit,
    ) {
        Ok((_, _, _, skipped)) => Ok((skipped, None)),
        Err(e) if !cancel.load(Ordering::Relaxed)
            && e.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error_code)
                == Some(rusqlite::ErrorCode::OperationInterrupted)
            && let Some((cache, parsed)) = eligible =>
        {
            // The preload finished before SQLite emitted a row. Pin a fresh snapshot.
            db.progress_handler(0, None::<fn() -> bool>);
            if !db.is_autocommit() {
                db.execute_batch("ROLLBACK")?;
            }
            if let Some(view) = cache.begin(db)?
                && view.stream(db, parsed, options, cancel, PAGE, None, |id| emit(Some(id)))?
            {
                return Ok((0, Some(ResultView {
                    path: cache.path.clone(),
                    view,
                    date_anchor: parsed.date_anchor,
                })));
            }
            let plan = search::plan_cancellable(db, query, options, None, cancel)?;
            let (_, _, _, skipped) = search::stream(db, &plan, cancel.clone(), |id| emit(Some(id)))?;
            Ok((skipped, None))
        }
        Err(e) => Err(e),
    }
}

fn worker(
    c: Config,
    q: String,
    opt: Options,
    mut generation: u64,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Req>,
    update: ResultUpdate,
    cache: Option<Arc<Cache>>,
) -> Result<()> {
    let start = Instant::now();
    let _cleanup = index::ReaderCleanup(&c);
    let (path, db) = index::active_reader(&c)?;
    let cache = cache.filter(|cache| cache.path == path);
    let parsed = cache.as_ref().and_then(|_| Names::query(&q, &opt));
    if let ResultUpdate::Refresh(refresh) = &update
        && let Some(previous) = &refresh.previous
        && previous.path == path
        && let Some(cache) = &cache
        && let Some(parsed) = parsed.as_ref()
        && previous.date_anchor == parsed.date_anchor
    {
        if let Some(view) = cache.begin(&db)?
            && !view.affects_results(&previous.view, &db, parsed, &opt)?
        {
            let current = ResultView {
                path,
                view,
                date_anchor: parsed.date_anchor,
            };
            post(generation, move |s, _| {
                if !cancel.load(Ordering::Relaxed) {
                    s.result_view.replace(Some(current));
                    s.refreshing.take();
                    if s.refresh_again.replace(false) {
                        schedule_refresh(s);
                    }
                }
            });
            return Ok(());
        }
        db.execute_batch("ROLLBACK")?;
    }
    let scratch = index::scratch()?;
    let mut spool = ResultSpool::new(&scratch)?;
    let mut out = BufWriter::new(spool.temp.as_file());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut n = 0;
    let mut published = 0;
    let mut last = Instant::now();
    let mut icons = Icons {
        map: HashMap::new(),
        limit: c.icon_cache.clamp(1, 2048),
    };
    let mut later = vec![];
    let (refresh, mut replacement) = match update {
        ResultUpdate::Stream => (None, None),
        ResultUpdate::Filter(sender) => (None, Some(sender)),
        ResultUpdate::Refresh(refresh) => (Some(refresh), None),
    };
    let emit = |id: Option<i64>| {
        if let Some(id) = id {
            id.hash(&mut hasher);
            out.write_all(&id.to_le_bytes())?;
            n += 1;
        }
        let publish = refresh.is_none()
            && published != n
            && (n == PAGE
                || last.elapsed() >= Duration::from_millis(65)
                || (replacement.is_none() && n == 1));
        if publish {
            out.flush()?;
            let count = n;
            if let Some(sender) = replacement.take() {
                let first = load_page(&db, &spool.file, 0, n, &mut icons)?;
                post(generation, move |s, w| show_filtered_results(s, w, sender, count, first));
            } else {
                post(generation, move |s, _| s.rows.size(count));
                if n == 1 || n == PAGE || (opt.content.is_some() && n < PAGE) {
                    page(&db, &spool.file, 0, n, &mut icons, generation)?;
                }
            }
            published = n;
            last = Instant::now();
        }
        if publish || (id.is_none() && refresh.is_none()) {
            for req in rx.try_iter().take(32) {
                match req {
                    Req::Page(_) => {
                        task(&db, &spool.file, published, req, &mut icons, generation, &cancel)?;
                    }
                    Req::Stop => anyhow::bail!("Cancelled"),
                    _ => later.push(req),
                }
            }
        }
        Ok(())
    };
    let (skipped, view) =
        search_ids(&db, &q, &opt, &cancel, cache.as_ref(), parsed.as_ref(), emit)?;
    drop(cache);
    out.flush()?;
    drop(out);
    let mut fingerprint = hasher.finish();
    let mut reordered_page = None;
    if opt.content.is_some() && n > 1 {
        let ordered = ResultSpool::new(&scratch)?;
        let mut out = BufWriter::new(ordered.temp.as_file());
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        search::ordered_content_matches(&db, |id| {
            id.hash(&mut hasher);
            Ok(out.write_all(&id.to_le_bytes())?)
        })?;
        let sorted = hasher.finish();
        if sorted != fingerprint {
            out.flush()?;
            drop(out);
            spool = ordered;
            fingerprint = sorted;
            if refresh.is_none() && replacement.is_none() {
                reordered_page = Some(load_page(&db, &spool.file, 0, n, &mut icons)?);
            }
        }
    }
    let elapsed = start.elapsed();
    if let Some(refresh) = refresh {
        let mut updated_pages = Vec::new();
        for (start, previous) in refresh.cached {
            let unchanged = previous.iter().enumerate().all(|(offset, old)| {
                id_at(&spool.file, start + offset)
                    .ok()
                    .and_then(|id| search::hit(&db, id).ok())
                    .as_ref()
                    == Some(old)
            });
            if !unchanged {
                updated_pages.push((start, load_page(&db, &spool.file, start, n, &mut icons)?));
            }
        }
        let (chosen, reply) = mpsc::sync_channel(1);
        let candidate = cancel.clone();
        post(generation, move |s, w| {
            if candidate.load(Ordering::Relaxed) {
                return;
            }
            s.refreshing.take();
            let same = s.rows.count.get() == n && s.rows.fingerprint.get() == Some(fingerprint);
            if !same {
                s.rows.reset();
                set_preview_controls(s, w, !s.preview_filters.borrow().is_empty());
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
            schedule_visible_previews(s);
            if s.refresh_again.replace(false) {
                schedule_refresh(s);
            }
        });
        generation = reply
            .recv_timeout(Duration::from_secs(2))
            .context("Search updated")?;
    }
    let replacement = if let Some(sender) = replacement {
        Some((sender, load_page(&db, &spool.file, 0, n, &mut icons)?))
    } else {
        None
    };
    post(generation, move |s, w| {
        if let Some((sender, first)) = replacement {
            show_filtered_results(s, w, sender, n, first);
        } else if let Some(first) = reordered_page {
            w.set_current(-1);
            s.rows.replace_results(n, Some(fingerprint), vec![(0, first)]);
        } else {
            s.rows.size(n);
        }
        schedule_visible_previews(s);
        s.rows.fingerprint.set(Some(fingerprint));
        s.result_view.replace(view);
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

    let mut ids_loaded = false;
    let mut order = (opt.sort.as_str(), opt.desc);
    for req in later.into_iter().chain(rx) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match req {
            Req::Sort(request) => {
                if request.cancel.load(Ordering::Relaxed) {
                    continue;
                }
                let requested = (request.order.column, request.order.descending);
                if order == requested || n <= 1 {
                    post(generation, move |s, _| {
                        if !request.cancel.load(Ordering::Relaxed) {
                            finish_sort(s);
                        }
                    });
                    continue;
                }
                let sorted = sort_results(
                    &db,
                    &spool,
                    n,
                    &request,
                    &mut ids_loaded,
                    &mut icons,
                    order.0 == requested.0,
                );
                let stop_worker = cancel.clone();
                db.progress_handler(1024, Some(move || stop_worker.load(Ordering::Relaxed)));
                post(generation, move |s, w| {
                    if request.cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    match sorted {
                        Ok(sorted) => {
                            let next = generation + 1;
                            // Requests already queued refer to the old order.
                            s.rows
                                .msg(Req::ReplaceOrder(sorted.spool, request.order, next));
                            s.generation.set(next);
                            w.set_current(-1);
                            s.rows
                                .replace_results(n, Some(sorted.fingerprint), sorted.pages);
                            w.invoke_scroll_results_to_top();
                            schedule_visible_previews(s);
                        }
                        Err(e) => w.set_status(localized_error(w, &e).into()),
                    }
                    finish_sort(s);
                });
            }
            Req::ReplaceOrder(sorted, sorted_by, next) => {
                spool = sorted;
                order = (sorted_by.column, sorted_by.descending);
                generation = next;
            }
            _ => match task(&db, &spool.file, n, req, &mut icons, generation, &cancel) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => post(generation, move |_, w| w.set_status(e.to_string().into())),
            },
        }
    }
    Ok(())
}
#[derive(Clone, Copy)]
enum SearchMode {
    Query,
    Filter { typing: bool },
    Refresh,
}

fn search(s: &State, w: &MainWindow) {
    start_search(s, w, SearchMode::Query);
}

fn start_search(s: &State, w: &MainWindow, mode: SearchMode) {
    if s.hidden.get() {
        return;
    }
    s.cancel.borrow().store(true, Ordering::Relaxed);
    s.preview_filters.take();
    s.result_view.take();
    if matches!(mode, SearchMode::Filter { .. }) {
        s.rows.stop_worker();
        s.rows.disable_previews();
    } else {
        s.rows.reset();
        w.set_current(-1);
    }
    set_preview_controls(s, w, false);
    s.generation.set(s.generation.get() + 1);
    s.searching.set(false);
    cancel_work(&s.refreshing);
    cancel_work(&s.sorting);
    s.pending_sort.take();
    s.refresh_again.set(false);
    s.refresh_timer.stop();
    run_search(s, w, mode);
}
fn has_file_search(w: &MainWindow) -> bool {
    !w.get_search_folder().is_empty()
        || w.get_filter_text()
        || w.get_filter_office()
        || w.get_filter_pdf()
        || w.get_filter_custom()
        || !w.get_query().trim().is_empty()
}
fn schedule_refresh(s: &State) {
    if s.refreshing.borrow().is_some() || s.sorting.borrow().is_some() || s.searching.get() {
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
                        && has_file_search(w)
                        && !w.get_body_enabled()
                    {
                        if s.rows.fingerprint.get().is_some() {
                            run_search(s, w, SearchMode::Refresh);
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
fn run_search(s: &State, w: &MainWindow, mode: SearchMode) {
    let generation = s.generation.get();
    let q = w.get_query().to_string();
    let c = s.config.borrow().clone();
    s.debounce.stop();
    let body = w.get_body_query().to_string();
    if (!has_file_search(w) && !w.get_body_enabled())
        || (w.get_body_enabled() && body.trim().is_empty())
    {
        if matches!(mode, SearchMode::Filter { .. }) {
            s.rows.reset();
            w.set_current(-1);
        }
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
    let request = w
        .get_body_enabled()
        .then_some(ContentSearch::SelectedTypes(body));
    let files = [
        w.get_filter_files().then_some(FileFilter::Files),
        w.get_filter_folders().then_some(FileFilter::Folders),
        w.get_filter_text().then_some(FileFilter::Text),
        w.get_filter_office().then_some(FileFilter::Office),
        w.get_filter_pdf().then_some(FileFilter::Pdf),
        w.get_filter_custom()
            .then(|| FileFilter::Custom(w.get_filter_extensions().to_string())),
    ]
    .into_iter()
    .flatten()
    .collect();
    let opt = Options {
        content: request,
        document_cache_mib: Some(c.document_cache_mib()),
        files,
        folder: s.search_folder.borrow().clone(),
        exclude_dev: w.get_exclude_dev(),
        exclude_hidden: w.get_exclude_hidden(),
        case: w.get_sensitive(),
        word: w.get_whole(),
        regex: w.get_regex_mode(),
        path: w.get_full_path(),
        sort: c.sort.clone(),
        desc: c.descending,
        ..Default::default()
    };
    if !matches!(mode, SearchMode::Refresh) {
        let filters = search::preview_filters(&q, &opt).unwrap_or_default();
        if matches!(mode, SearchMode::Query) {
            set_preview_controls(s, w, !filters.is_empty());
        }
        s.preview_filters.replace(filters.into());
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let cache = s.cache.borrow().clone();
    let (tx, rx) = mpsc::channel();
    if matches!(mode, SearchMode::Refresh) {
        s.refreshing.replace(Some(cancel.clone()));
        let cached = s
            .rows
            .pages
            .borrow()
            .iter()
            .map(|(start, rows)| (*start, rows.iter().map(|(hit, _)| hit.clone()).collect()))
            .collect();
        let refresh = Refresh { sender: tx, cached, previous: s.result_view.borrow().clone() };
        std::thread::spawn(move || {
            if worker(
                c,
                q,
                opt,
                generation,
                cancel.clone(),
                rx,
                ResultUpdate::Refresh(refresh),
                cache,
            )
            .is_err()
            {
                post(generation, move |s, _| {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    s.refreshing.take();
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
    let update = if matches!(mode, SearchMode::Filter { .. }) {
        ResultUpdate::Filter(tx)
    } else {
        s.rows.send.replace(Some(tx));
        ResultUpdate::Stream
    };
    w.set_status(
        if w.get_ko() {
            "검색 중…"
        } else {
            "Searching…"
        }
        .into(),
    );
    let delay = if cache.is_some() && opt.content.is_none() { 18 } else { 35 };
    let pending = RefCell::new(Some((c, q, opt, cancel, rx, update, cache)));
    let spawn = move || {
        if let Some((c, q, opt, cancel, rx, update, cache)) = pending.take() {
            std::thread::spawn(move || {
                if let Err(e) = worker(c, q, opt, generation, cancel.clone(), rx, update, cache)
                    && !cancel.load(Ordering::Relaxed)
                {
                    post(generation, move |s, w| {
                        s.searching.set(false);
                        cancel_work(&s.sorting);
                        s.pending_sort.take();
                        if matches!(mode, SearchMode::Filter { .. })
                            && s.rows.send.borrow().is_none()
                        {
                            s.rows.reset();
                            w.set_current(-1);
                        }
                        if s.refresh_again.replace(false) {
                            schedule_refresh(s);
                        }
                        w.set_status(localized_error(w, &e).into())
                    });
                }
            });
        }
    };
    if matches!(mode, SearchMode::Filter { typing: false }) {
        spawn();
    } else {
        s.debounce.start(slint::TimerMode::SingleShot, Duration::from_millis(delay), spawn);
    }
}

fn preview_text(result: Result<LineMatches>, ko: bool) -> Vec<SharedString> {
    match result {
        Ok(result) if !result.lines.is_empty() => {
            let mut lines = result
                .lines
                .into_iter()
                .map(|line| {
                    let suffix = if line.truncated { "…" } else { "" };
                    format!(
                        "{}: {}{suffix}",
                        line.line_number,
                        line.text.replace('\t', "    ")
                    )
                    .into()
                })
                .collect::<Vec<_>>();
            if result.truncated {
                lines.push(
                    if ko {
                        "나머지 일치 줄이 생략되었습니다"
                    } else {
                        "More matching lines omitted"
                    }
                    .into(),
                );
            }
            lines
        }
        Ok(_) => vec![
            if ko {
                "일치하는 줄이 없습니다"
            } else {
                "No matching lines"
            }
            .into(),
        ],
        Err(_) => vec![
            if ko {
                "파일의 일치 줄을 읽을 수 없습니다"
            } else {
                "Could not read matching lines"
            }
            .into(),
        ],
    }
}

fn preview_loading(w: &MainWindow) -> SharedString {
    if w.get_ko() {
        "일치 줄 검색 중…"
    } else {
        "Searching for matching lines…"
    }
    .into()
}

fn set_preview_controls(s: &State, w: &MainWindow, enabled: bool) {
    s.rows.preview_enabled.set(enabled);
    w.set_content_previews(enabled);
    w.set_has_expanded_previews(enabled && s.rows.has_expanded_previews());
    w.set_sticky_preview(StickyPreview::default());
}

fn schedule_visible_previews(s: &State) {
    if s.rows.preview_enabled.get() && !s.preview_timer.running() {
        s.preview_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(16),
            || {
                state(update_visible_previews);
            },
        );
    }
}

fn keep_preview_scroll(s: &State, w: &MainWindow, update: impl FnOnce()) {
    if !s.rows.preview_enabled.get() {
        update();
        return;
    }
    let y = w.get_result_scroll_y();
    let first = w.get_first_visible_result_row().max(0) as usize;
    let (file, _) = s.rows.previews.borrow().file_row(first);
    let offset = first - s.rows.visual_row(file);
    update();
    if file < s.rows.count.get() {
        let start = s.rows.visual_row(file);
        let end = s.rows.visual_row(file + 1);
        let new_first = start + offset.min(end - start - 1);
        if new_first != first {
            w.invoke_restore_results_scroll(y, new_first as i32 - first as i32);
        }
    }
}

fn update_visible_previews(s: &State, w: &MainWindow) {
    if !s.rows.preview_enabled.get() {
        return;
    }
    w.set_has_expanded_previews(s.rows.has_expanded_previews());
    if s.hidden.get() || w.get_settings() {
        return;
    }
    let first = w.get_first_visible_result_row().max(0) as usize;
    w.set_sticky_preview(s.rows.sticky_preview(first));
    if !s.rows.previews.borrow().all {
        return;
    }
    let end = (first + w.get_visible_result_rows().max(1) as usize).min(s.rows.row_count());
    for visual in first..end {
        if s.preview_workers.get() >= 4 {
            break;
        }
        let (file, kind) = s.rows.previews.borrow().file_row(visual);
        if !matches!(kind, PreviewRow::Waiting) {
            continue;
        }
        if let Some(hit) = s.rows.selected(file) {
            if !hit.directory {
                let cancel = s.rows.open_preview(file, hit.id, preview_loading(w));
                spawn_preview(s, w, hit, cancel);
            }
        } else {
            s.rows.request_page(file);
        }
    }
}

fn toggle_content_preview(s: &State, w: &MainWindow, file: i32) {
    if file < 0 || !s.rows.preview_enabled.get() {
        return;
    }
    let Some(hit) = s.rows.selected(file as usize).filter(|hit| !hit.directory) else {
        return;
    };
    keep_preview_scroll(s, w, || {
        if let Some(cancel) = s
            .rows
            .toggle_preview(file as usize, hit.id, preview_loading(w))
        {
            spawn_preview(s, w, hit, cancel);
        }
    });
    update_visible_previews(s, w);
}

fn toggle_all_content_previews(s: &State, w: &MainWindow) {
    if !s.rows.preview_enabled.get() {
        return;
    }
    let first = w.get_first_visible_result_row().max(0) as usize;
    let (file, _) = s.rows.previews.borrow().file_row(first);
    s.rows.set_all_previews(!s.rows.has_expanded_previews());
    w.invoke_scroll_results_to_row(s.rows.visual_row(file) as i32);
    update_visible_previews(s, w);
}

fn spawn_preview(s: &State, w: &MainWindow, hit: Hit, cancel: Arc<AtomicBool>) {
    let filters = s.preview_filters.borrow().clone();
    let task_cancel = cancel.clone();
    s.preview_workers.set(s.preview_workers.get() + 1);
    let spawn = std::thread::Builder::new().spawn(move || {
        let limits = LineLimits {
            count: 50,
            line_bytes: 4096,
            total_bytes: 32 << 10,
        };
        let result = std::panic::catch_unwind(|| {
            search::preview_lines(&hit.path, &filters, limits, &task_cancel)
        })
        .unwrap_or_else(|_| Err(anyhow::anyhow!("File parser failed unexpectedly")));
        let _ = slint::invoke_from_event_loop(move || {
            state(|s, w| {
                s.preview_workers.set(s.preview_workers.get() - 1);
                if !task_cancel.load(Ordering::Relaxed) {
                    keep_preview_scroll(s, w, || {
                        s.rows.finish_preview(
                            hit.id,
                            &task_cancel,
                            preview_text(result, w.get_ko()),
                        );
                    });
                }
                schedule_visible_previews(s);
            });
        });
    });
    if let Err(error) = spawn {
        s.preview_workers.set(s.preview_workers.get() - 1);
        s.rows
            .finish_preview(hit.id, &cancel, preview_text(Err(error.into()), w.get_ko()));
    }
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
fn column_labels(w: &MainWindow, c: &Config) -> [SharedString; 4] {
    let labels = if w.get_ko() {
        ["파일명", "경로", "크기", "수정 날짜"]
    } else {
        ["Name", "Path", "Size", "Modified"]
    };
    std::array::from_fn(|i| {
        let arrow = if SORT_COLUMNS[i] == c.sort {
            if c.descending { " ▼" } else { " ▲" }
        } else {
            ""
        };
        format!("{}{arrow}", labels[i]).into()
    })
}
fn columns(w: &MainWindow, c: &Config) {
    w.set_sort_by_relevance(c.sort == "relevance");
    w.set_columns(
        Rc::new(VecModel::from(
            column_labels(w, c)
                .into_iter()
                .enumerate()
                .map(|(i, label)| Column {
                    label,
                    shown: c.columns[i],
                    width: c.widths[i].clamp(48, 1600) as f32,
                })
                .collect::<Vec<_>>(),
        ))
        .into(),
    );
}
thread_local! {static WINDOWS_FONTS:Vec<String>=shell::font_families();}

fn path_input(text: &str) -> &str {
    let path = text.trim();
    path.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(path)
}

fn display_path_input(path: &Path) -> String {
    let path = path.to_string_lossy();
    if path.trim() == path {
        path.into_owned()
    } else {
        format!("\"{path}\"")
    }
}

fn parse_excludes(text: &str) -> (Vec<PathBuf>, Vec<String>) {
    let mut paths = Vec::new();
    let mut names = Vec::new();
    for entry in text.split('|').map(path_input).filter(|e| !e.is_empty()) {
        if Path::new(entry).is_absolute() {
            paths.push(PathBuf::from(entry));
        } else {
            names.push(entry.to_owned());
        }
    }
    (paths, names)
}

#[test]
fn settings_path_inputs_preserve_spaces_and_accept_copied_paths() {
    assert_eq!(
        parse_excludes(
            r#" c:\temp | C:\Program Files | "C:\My Documents" | temp | pagefile.sys | "#
        ),
        (
            vec![
                PathBuf::from(r"c:\temp"),
                PathBuf::from(r"C:\Program Files"),
                PathBuf::from(r"C:\My Documents"),
            ],
            vec!["temp".to_owned(), "pagefile.sys".to_owned()],
        )
    );
    let store = Path::new(r"C:\My Index");
    assert_eq!(Path::new(path_input(r#" "C:\My Index" "#)), store);
    let extended = Path::new("\\\\?\\C:\\Index ");
    assert_eq!(path_input(&display_path_input(extended)), extended.to_str().unwrap());
}

fn setup(w: &MainWindow, c: &Config) {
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
    w.set_excludes(
        c.exclude
            .iter()
            .map(|path| display_path_input(path))
            .chain(c.excluded_names.iter().cloned())
            .collect::<Vec<_>>()
            .join(" | ")
            .into(),
    );
    w.set_folder_choices(ModelRc::new(VecModel::from(
        config::DEVELOPMENT_FOLDERS
            .iter()
            .map(|&name| FolderChoice {
                name: name.into(),
                excluded: c.excludes_folder_name(name.as_ref()),
            })
            .collect::<Vec<_>>(),
    )));
    w.set_store_path(display_path_input(&c.index_store).into());
    w.set_system_ko(config::windows_korean());
    w.set_language(match c.language.as_str() {
        "ko" => 1,
        "en" => 2,
        _ => 0,
    });
    w.set_startup(c.autostart);
    w.set_hidden_start(c.start_hidden);
    w.set_explorer_search_menu(shell::explorer_search_menu_enabled());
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
    w.set_document_cache_mib(c.document_cache_mib().to_string().into());
    w.set_icon_cache(c.icon_cache.to_string().into());
    w.set_threads(c.threads.to_string().into());
    w.set_retention(c.retention().to_string().into());
    w.set_checkpoint(c.checkpoint_pages.to_string().into());
    set_history(w, &c.history);
    set_saved_filters(w, &c.filters, w.get_saved_choice());
    columns(w, c);
}
fn save(s: &State, w: &MainWindow) -> Result<()> {
    let mut c = s.config.borrow().clone();
    let (paths, names) = parse_excludes(&w.get_excludes());
    c.exclude = paths;
    c.excluded_names = names;
    c.excluded_folder_names = w
        .get_folder_choices()
        .iter()
        .filter(|folder| folder.excluded)
        .map(|folder| folder.name.to_string())
        .collect();
    c.all_drives = w.get_all_drives();
    c.excluded_drives = w
        .get_drive_choices()
        .iter()
        .filter(|d| d.excluded)
        .map(|d| PathBuf::from(d.path.as_str()))
        .collect();
    ensure!(
        c.excluded_names
            .iter()
            .all(|name| !name.contains(['\\', '/', ':'])),
        "Enter absolute paths or separate folder and file names"
    );
    let store_path = w.get_store_path();
    let store_path = Path::new(path_input(&store_path));
    if store_path.as_os_str().is_empty() {
        c.index_dir = None;
    } else if store_path != c.index_store {
        c.index_dir = Some(store_path.to_owned());
    }
    c.resolve()?;
    c.cache_mib = w.get_cache_mib().parse::<u32>()?.clamp(1, 256);
    c.document_cache_mib = w.get_document_cache_mib().trim().parse::<u32>()?;
    ensure!(c.document_cache_mib <= Config::MAX_DOCUMENT_CACHE_MIB,
        "Document text cache must be between 0 and {} MiB", Config::MAX_DOCUMENT_CACHE_MIB);
    c.icon_cache = w.get_icon_cache().parse::<usize>()?.clamp(1, 2048);
    c.threads = w.get_threads().parse::<u32>()?.clamp(1, 8);
    c.retain_seconds = w.get_retention().parse::<u32>()?.clamp(TRAY_RELEASE_SECONDS, 600);
    c.checkpoint_pages = w.get_checkpoint().parse::<u32>()?.clamp(32, 16384);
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
    let reindex = index::signature(&old)? != index::signature(&c)? || old.index_store != c.index_store;
    let cache_mode_changed = old.mode != c.mode;
    drop(old);
    let explorer_menu = w.get_explorer_search_menu();
    if explorer_menu || shell::explorer_search_menu_enabled() {
        shell::set_explorer_search_menu(
            explorer_menu,
            config::korean(&c.language, config::windows_korean()),
        )?;
    }
    c.save()?;
    *s.config.borrow_mut() = c.clone();
    setup(w, &c);
    w.set_settings(false);
    engine_text(
        w,
        &fs::read_to_string(config::home()?.join("engine.txt")).unwrap_or_default(),
    );
    tray::signal(if reindex { "reload" } else { "preferences" })?;
    if cache_mode_changed {
        clear_cache(s);
    }
    warm_index(s);
    search(s, w);
    Ok(())
}
fn selected_entry(index: i32) -> Option<usize> {
    usize::try_from(index).ok()?.checked_sub(1)
}

fn set_history(w: &MainWindow, entries: &[String]) {
    let choice = selected_entry(w.get_history_choice())
        .and_then(|i| w.get_history().row_data(i + 1))
        .and_then(|value| entries.iter().position(|entry| entry == value.as_str()))
        .map_or(0, |i| i as i32 + 1);
    w.set_history(strings(
        if w.get_ko() { "검색 기록" } else { "History" },
        entries,
    ));
    w.set_history_choice(choice);
}

fn save_history(s: &State, w: &MainWindow, config: Config) -> Result<()> {
    config.save()?;
    set_history(w, &config.history);
    s.config.replace(config);
    Ok(())
}

fn remember_history(s: &State, w: &MainWindow, query: &str) -> Result<()> {
    if query.trim().is_empty() {
        return Ok(());
    }
    let mut config = s.config.borrow().clone();
    let entries = &mut config.history;
    if entries.first().is_some_and(|entry| entry == query) {
        return Ok(());
    }
    entries.retain(|entry| entry != query);
    entries.insert(0, query.to_owned());
    entries.truncate(100);
    save_history(s, w, config)
}

fn clear_history(s: &State, w: &MainWindow) -> Result<()> {
    s.history_timer.stop();
    s.pending_history.take();
    let mut config = s.config.borrow().clone();
    if config.history.is_empty() {
        return Ok(());
    }
    config.history.clear();
    save_history(s, w, config)
}

fn queue_history(s: &State, w: &MainWindow) {
    let query = w.get_query();
    if !query.trim().is_empty() {
        s.pending_history.replace(Some(query));
        s.history_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(700),
            || state(|s, w| error(flush_history(s, w))),
        );
    }
}

fn flush_history(s: &State, w: &MainWindow) -> Result<()> {
    s.history_timer.stop();
    if let Some(query) = s.pending_history.take()
        && let Err(e) = remember_history(s, w, &query)
    {
        s.pending_history.replace(Some(query));
        return Err(e);
    }
    Ok(())
}
fn native(s: &State, i: usize) -> Result<Hit> {
    let h = s.rows.selected(i).context("Select a loaded result")?;
    ensure!(h.path.try_exists()?, "File or folder no longer exists");
    Ok(h)
}
fn set_search_folder(s: &State, w: &MainWindow, folder: Option<PathBuf>) {
    let label = folder
        .as_deref()
        .map_or_else(SharedString::default, |path| path.to_string_lossy().as_ref().into());
    w.set_search_folder(label);
    s.search_folder.replace(folder);
}

fn apply_explorer_folder(s: &State, w: &MainWindow, folder: PathBuf) {
    w.set_settings(false);
    w.set_query("".into());
    w.set_body_query("".into());
    set_search_folder(s, w, Some(folder));
}

fn saved_filter_label(filter: &SavedFilter, ko: bool) -> String {
    let preset = match filter {
        SavedFilter::Preset(preset) => preset,
        SavedFilter::Query(query) => {
            return format!("{query} · {}", if ko { "검색어만" } else { "Query only" });
        }
    };
    let mut parts = Vec::new();
    if !preset.query.trim().is_empty() {
        parts.push(preset.query.clone());
    }
    if let Some(folder) = &preset.folder {
        parts.push(PathBuf::from(folder).to_string_lossy().into_owned());
    }
    if preset.body_enabled {
        let body = if ko { "본문 검색" } else { "File contents" };
        parts.push(if preset.body_query.trim().is_empty() {
            body.to_owned()
        } else {
            format!("{body} “{}”", preset.body_query)
        });
    }
    parts.extend(
        [
            (preset.exclude_dev, "개발 폴더 제외", "Skip dev folders"),
            (preset.exclude_hidden, "숨김 파일 제외", "Skip hidden"),
            (preset.files, "파일", "Files"),
            (preset.folders, "폴더", "Folders"),
            (preset.text, "텍스트", "Text"),
            (preset.office, "오피스", "Office"),
            (preset.pdf, "PDF", "PDF"),
            (preset.case_sensitive, "대소문자", "Match case"),
            (preset.whole_word, "단어", "Whole word"),
            (preset.regex, "정규식", "Regex"),
            (preset.full_path, "전체 경로", "Full path"),
        ]
        .into_iter()
        .filter(|(enabled, _, _)| *enabled)
        .map(|(_, korean, english)| if ko { korean } else { english }.to_owned()),
    );
    if preset.custom {
        let custom = if ko { "커스텀" } else { "Custom" };
        parts.push(if preset.extensions.trim().is_empty() {
            custom.to_owned()
        } else {
            format!("{custom} ({})", preset.extensions)
        });
    }
    if parts.is_empty() {
        return if ko { "기본 검색 조건" } else { "Default search" }.to_owned();
    }
    parts.join(" · ")
}

fn set_saved_filters(w: &MainWindow, filters: &[SavedFilter], choice: i32) {
    let ko = w.get_ko();
    let labels: Vec<_> = filters
        .iter()
        .map(|filter| saved_filter_label(filter, ko))
        .collect();
    w.set_saved(strings(
        if ko { "저장한 필터" } else { "Saved filters" },
        &labels,
    ));
    w.set_saved_choice(choice.clamp(0, labels.len() as i32));
}

fn save_filters(s: &State, w: &MainWindow, config: Config, choice: i32) -> Result<()> {
    config.save()?;
    set_saved_filters(w, &config.filters, choice);
    s.config.replace(config);
    Ok(())
}

fn save_current_filter(s: &State, w: &MainWindow) -> Result<()> {
    let filter = SavedFilter::Preset(SearchPreset {
        query: w.get_query().to_string(),
        folder: s.search_folder.borrow().as_deref().map(Into::into),
        body_enabled: w.get_body_enabled(),
        body_query: w.get_body_query().to_string(),
        exclude_dev: w.get_exclude_dev(),
        exclude_hidden: w.get_exclude_hidden(),
        files: w.get_filter_files(),
        folders: w.get_filter_folders(),
        text: w.get_filter_text(),
        office: w.get_filter_office(),
        pdf: w.get_filter_pdf(),
        custom: w.get_filter_custom(),
        extensions: w.get_filter_extensions().to_string(),
        case_sensitive: w.get_sensitive(),
        whole_word: w.get_whole(),
        regex: w.get_regex_mode(),
        full_path: w.get_full_path(),
    });
    let mut config = s.config.borrow().clone();
    if config.filters.first() == Some(&filter) {
        w.set_saved_choice(1);
        return Ok(());
    }
    config.filters.retain(|entry| entry != &filter);
    config.filters.insert(0, filter);
    config.filters.truncate(64);
    save_filters(s, w, config, 1)
}

fn apply_saved_filter(s: &State, w: &MainWindow) {
    let Some(index) = selected_entry(w.get_saved_choice()) else {
        return;
    };
    let filter = s.config.borrow().filters.get(index).cloned();
    match filter {
        Some(SavedFilter::Query(query)) => w.set_query(query.into()),
        Some(SavedFilter::Preset(preset)) => {
            w.set_query(preset.query.into());
            set_search_folder(s, w, preset.folder.as_ref().map(PathBuf::from));
            w.set_body_enabled(preset.body_enabled);
            w.set_body_query(preset.body_query.into());
            w.set_exclude_dev(preset.exclude_dev);
            w.set_exclude_hidden(preset.exclude_hidden);
            w.set_filter_files(preset.files);
            w.set_filter_folders(preset.folders);
            w.set_filter_text(preset.text);
            w.set_filter_office(preset.office);
            w.set_filter_pdf(preset.pdf);
            w.set_filter_custom(preset.custom);
            w.set_filter_extensions(preset.extensions.into());
            w.set_sensitive(preset.case_sensitive);
            w.set_whole(preset.whole_word);
            w.set_regex_mode(preset.regex);
            w.set_full_path(preset.full_path);
        }
        None => return,
    }
    start_search(s, w, SearchMode::Filter { typing: false });
}

fn delete_saved_filter(s: &State, w: &MainWindow) -> Result<()> {
    let Some(index) = selected_entry(w.get_saved_choice()) else {
        return Ok(());
    };
    let mut config = s.config.borrow().clone();
    if index >= config.filters.len() {
        return Ok(());
    }
    config.filters.remove(index);
    save_filters(s, w, config, 0)
}

fn act(s: &State, w: &MainWindow, id: &str) -> Result<()> {
    let i = w.get_current().max(0) as usize;
    match id {
        "open" => {
            let h = native(s, i)?;
            error(flush_history(s, w));
            error(remember_history(s, w, &w.get_query()));
            shell::exec("open", &h.native, None)?;
        }
        "parent" => {
            let h = native(s, i)?;
            shell::exec("open", h.path.parent().unwrap_or(&h.path).as_os_str(), None)?;
        }
        "location" => shell::location(&native(s, i)?.path)?,
        "about" => w.invoke_open_about(),
        "help" => w.invoke_open_help(),
        "mcp-config" => {
            let executable = std::env::current_exe()?;
            let config = s.config.borrow();
            let data_dir = std::env::var_os("RSEEKLITE_HOME").map(|_| config.app_home.as_path());
            w.invoke_open_mcp_config(mcp::client_config(&executable, data_dir)?.into());
        }
        "pick-folder" => {
            let initial = s.search_folder.borrow().clone();
            let title = if w.get_ko() {
                "검색할 폴더 선택"
            } else {
                "Select a folder to search"
            };
            if let Some(folder) = shell::pick_folder(title, initial.as_deref())? {
                set_search_folder(s, w, Some(folder));
                search(s, w);
            }
            w.invoke_focus_query();
        }
        "clear-folder" => {
            set_search_folder(s, w, None);
            search(s, w);
            w.invoke_focus_query();
        }
        "open-index-folder" => {
            let path = w.get_store_path();
            let folder = Path::new(path_input(&path));
            let folder = if folder.as_os_str().is_empty() {
                s.config.borrow().index_store.clone()
            } else {
                folder.to_owned()
            };
            ensure!(folder.is_absolute(), "Index path must be absolute");
            ensure!(folder.is_dir(), "Index folder does not exist");
            shell::exec("open", folder.as_os_str(), None)?;
        }
        "pick-index-folder" => {
            let title = if w.get_ko() {
                "색인 저장 폴더 선택"
            } else {
                "Choose an index folder"
            };
            let draft = w.get_store_path();
            let draft = Path::new(path_input(&draft));
            let initial = if draft.is_absolute() {
                draft.to_owned()
            } else {
                s.config.borrow().index_store.clone()
            };
            if let Some(folder) = shell::pick_folder(title, Some(&initial))? {
                ensure!(folder.to_str().is_some(), "Index folder requires a Unicode path");
                w.set_store_path(display_path_input(&folder).into());
            }
        }
        "open-repository" => shell::exec("open", OsStr::new(env!("CARGO_PKG_REPOSITORY")), None)?,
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
        "bookmark" => save_current_filter(s, w)?,
        "apply-filter" => apply_saved_filter(s, w),
        "clear-history" => clear_history(s, w)?,
        "delete-filter" => delete_saved_filter(s, w)?,
        "sort-relevance" => {
            {
                let mut config = s.config.borrow_mut();
                config.sort = "relevance".into();
                config.descending = false;
                columns(w, &config);
            }
            search(s, w);
        }
        "rebuild" => {
            tray::signal("rebuild")?;
        }
        "install-service" | "uninstall-service" => {
            let mode = if id == "install-service" {
                "--install-service"
            } else {
                "--uninstall-service"
            };
            std::thread::spawn(move || {
                let result = shell::elevate(mode);
                let available = ntfs::service::available();
                let _ = slint::invoke_from_event_loop(move || {
                    state(|_, w| w.set_ntfs_service_available(available));
                    error(result);
                });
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
                    if !s.hidden.get() {
                        warm_index(s);
                        if has_file_search(w) && !w.get_body_enabled() {
                            schedule_refresh(s);
                        }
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
        let cache = index::active(&c).ok().map(Cache::new);
        if let Some(cache) = &cache {
            cache.warm(c.clone(), report_indexed_count);
        }
        window(&c, bench.as_deref(), start, pass, cache)?;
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
fn filter_tooltip(items: &[&str], prefix: &str) -> StyledText {
    let separator = format!(", {prefix}");
    let text = items
        .chunks(3)
        .map(|line| format!("{prefix}{}", line.join(&separator)))
        .collect::<Vec<_>>()
        .join("\n");
    StyledText::from_plain_text(&text)
}

fn menu_check([r, g, b]: [u8; 3]) -> Image {
    const CHECK: [&[u8; 16]; 16] = [
        b"                ",
        b"                ",
        b"             ## ",
        b"            ### ",
        b"           ###  ",
        b"          ###   ",
        b"         ###    ",
        b"  ##    ###     ",
        b"  ###  ###      ",
        b"   ######       ",
        b"    ####        ",
        b"     ##         ",
        b"                ",
        b"                ",
        b"                ",
        b"                ",
    ];
    let ink = Rgba8Pixel { r, g, b, a: 255 };
    let mut image = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for (pixel, &mask) in image
        .make_mut_slice()
        .iter_mut()
        .zip(CHECK.into_iter().flatten())
    {
        if mask == b'#' {
            *pixel = ink;
        }
    }
    Image::from_rgba8(image)
}

fn window(
    c: &Config,
    bench: Option<&str>,
    start: Instant,
    pass: usize,
    cache: Option<Arc<Cache>>,
) -> Result<()> {
    let w = MainWindow::new()?;
    w.set_relevance_mark_light(menu_check([237, 243, 255]));
    w.set_relevance_mark_dark(menu_check([23, 35, 58]));
    w.set_ntfs_service_available(ntfs::service::available());
    w.set_app_version(env!("CARGO_PKG_VERSION").into());
    w.set_repository_url(env!("CARGO_PKG_REPOSITORY").into());
    let office_extensions = crate::content::OFFICE.split_whitespace().collect::<Vec<_>>();
    w.set_office_extensions(filter_tooltip(&office_extensions, "."));
    w.set_development_folders(filter_tooltip(config::DEVELOPMENT_FOLDERS, ""));
    let rows = Rc::new(Rows::new());
    w.set_rows(rows.clone().into());
    setup(&w, &c);
    let s = Rc::new(State {
        ui: w.as_weak(),
        rows,
        config: RefCell::new(c.clone()),
        search_folder: Default::default(),
        cache: RefCell::new(cache),
        result_view: Default::default(),
        generation: Cell::new(0),
        cancel: Default::default(),
        preview_filters: Default::default(),
        preview_timer: Default::default(),
        preview_workers: Default::default(),
        debounce: Default::default(),
        history_timer: Default::default(),
        pending_history: Default::default(),
        refresh_timer: Default::default(),
        searching: Cell::new(false),
        refreshing: Default::default(),
        sorting: Default::default(),
        pending_sort: Default::default(),
        refresh_again: Cell::new(false),
        idle: Default::default(),
        release: Default::default(),
        hidden: Cell::new(false),
    });
    STATE.with(|v| *v.borrow_mut() = Some(s.clone()));
    w.on_native_theme(|theme| state(|_, w| native_theme(w, theme)));
    w.on_search(|| state(search));
    w.on_query_edited(|| {
        state(|s, w| {
            search(s, w);
            queue_history(s, w);
        })
    });
    w.on_filter_search(|typing| state(|s, w| start_search(s, w, SearchMode::Filter { typing })));
    w.on_copy_mcp_config(|config| shell::copy(config.to_string()).is_ok());
    w.on_action(|id| {
        if matches!(
            id.as_str(),
            "about" | "help" | "mcp-config" | "pick-folder" | "pick-index-folder"
        ) {
            // Let Slint close the menu and restore focus before opening another popup.
            slint::Timer::single_shot(Duration::ZERO, move || {
                state(|s, w| {
                    if !s.hidden.get() {
                        error(act(s, w, &id));
                    }
                });
            });
        } else {
            state(|s, w| error(act(s, w, &id)));
        }
    });
    w.on_save_config(|| state(|s, w| error(save(s, w))));
    w.on_record_query(|| {
        state(|s, w| {
            error(flush_history(s, w));
            error(remember_history(s, w, &w.get_query()));
        })
    });
    w.on_select_row(|i, ctrl, shift| {
        state(|s, w| {
            w.set_plain_selection(!ctrl && !shift);
            s.rows.sel.borrow_mut().choose(i as usize, ctrl, shift);
            if ctrl || shift {
                s.rows.update_selection();
            }
        })
    });
    w.on_move_file(|delta| {
        state(|s, w| {
            let count = s.rows.count.get();
            if count > 0 {
                let current = (w.get_current() + delta).clamp(0, count as i32 - 1);
                w.set_current(current);
                w.invoke_select_row(current, false, false);
                w.invoke_reveal_row(s.rows.visual_row(current as usize) as i32);
            }
        })
    });
    w.on_toggle_preview(|file| state(|s, w| toggle_content_preview(s, w, file)));
    w.on_toggle_all_previews(|| state(toggle_all_content_previews));
    w.on_visible_previews_changed(|| state(|s, _| schedule_visible_previews(s)));
    w.on_context(|i| {
        state(|s, w| {
            // Explorer-like: right-clicking outside the current selection selects that row,
            // while right-clicking a row that is already selected keeps the selection intact.
            let selected = s.rows.sel.borrow().has(i as usize);
            if !selected {
                w.set_plain_selection(true);
                s.rows.sel.borrow_mut().choose(i as usize, false, false);
            }
            w.set_current(i);
            let path = match native(s, i as usize) {
                Ok(hit) => hit.path,
                Err(e) => return error(Err(e)),
            };
            // TrackPopupMenu runs a Windows message loop. Let Slint finish the
            // right-button release before handing pointer input to that loop.
            slint::Timer::single_shot(Duration::ZERO, move || {
                state(|s, w| {
                    if !s.hidden.get() {
                        let result = shell::context(&path, false);
                        w.window().dispatch_event(slint::platform::WindowEvent::PointerExited);
                        error(result);
                    }
                });
            });
        })
    });
    w.on_drag(|i| {
        state(|s, _| error(native(s, i as usize).and_then(|h| shell::context(&h.path, true))))
    });
    w.on_sorting(|i| {
        state(|s, w| {
            let col = SORT_COLUMNS[i as usize];
            let descending = {
                let mut c = s.config.borrow_mut();
                c.descending = c.sort == col && !c.descending;
                c.sort = col.into();
                w.set_sort_by_relevance(false);
                let model = w.get_columns();
                for (i, label) in column_labels(w, &c).into_iter().enumerate() {
                    if let Some(mut column) = model.row_data(i)
                        && column.label != label
                    {
                        column.label = label;
                        model.set_row_data(i, column);
                    }
                }
                c.descending
            };
            request_sort(
                s,
                w,
                SortOrder {
                    column: col,
                    descending,
                },
            );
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
                let tabs = (0..4)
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
    if bench.is_none()
        && let Some(folder) = tray::take_folder(&index::scratch()?)?
    {
        apply_explorer_folder(&s, &w, folder);
    }
    w.invoke_focus_query();
    warm_index(&s);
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
    let history_result = flush_history(&s, &w);
    let pos = w.window().position();
    let size = w.window().size();
    let mut c = s.config.borrow_mut();
    if !s.hidden.get() && size.width > 0 {
        c.geometry = Some([pos.x, pos.y, size.width as i32, size.height as i32]);
    }
    if bench.is_none() {
        c.save()?;
    }
    release_search(&s, &w);
    STATE.with(|v| v.borrow_mut().take());
    history_result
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
fn release_search(s: &State, w: &MainWindow) {
    clear_cache(s);
    s.result_view.take();
    s.generation.set(s.generation.get() + 1);
    s.cancel.borrow().store(true, Ordering::Relaxed);
    s.preview_filters.take();
    cancel_work(&s.refreshing);
    cancel_work(&s.sorting);
    s.pending_sort.take();
    s.debounce.stop();
    s.refresh_timer.stop();
    s.searching.set(false);
    s.refresh_again.set(false);
    s.rows.reset();
    set_preview_controls(s, w, false);
    w.set_current(-1);
}

fn hide(s: &State, w: &MainWindow) -> Result<()> {
    if s.hidden.get() {
        return Ok(());
    }
    error(flush_history(s, w));
    let mut c = s.config.borrow_mut();
    let p = w.window().position();
    let size = w.window().size();
    if !w.window().is_minimized() {
        c.geometry = Some([p.x, p.y, size.width as i32, size.height as i32]);
    }
    let retention = c.retention();
    drop(c);
    w.invoke_close_about();
    w.invoke_close_help();
    w.invoke_close_mcp_config();
    w.hide()?;
    s.hidden.set(true);
    s.refresh_timer.stop();
    if retention > TRAY_RELEASE_SECONDS {
        s.release.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(TRAY_RELEASE_SECONDS.into()),
            || state(release_search),
        );
    }
    s.idle.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(retention.into()),
        || {
            let _ = slint::quit_event_loop();
        },
    );
    Ok(())
}

fn show_search(s: &State, w: &MainWindow) -> Result<()> {
    let folder = tray::take_folder(&index::scratch()?)?;
    let from_explorer = folder.is_some();
    s.idle.stop();
    s.release.stop();
    let was_hidden = s.hidden.replace(false);
    if let Some(folder) = folder {
        apply_explorer_folder(s, w, folder);
    } else if was_hidden {
        w.set_query("".into());
        w.set_body_query("".into());
    }
    if was_hidden {
        w.set_ntfs_service_available(ntfs::service::available());
        warm_index(s);
        w.show()?;
    }
    if was_hidden || from_explorer {
        search(s, w);
    }
    w.window().set_minimized(false);
    if from_explorer {
        use slint::winit_030::WinitWindowAccessor;
        w.window().with_winit_window(|native| native.focus_window());
    }
    w.invoke_focus_query();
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
            // Auto-reset events have owner-only DACLs and carry no message payload.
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
                    0 => error(show_search(s, w)),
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
