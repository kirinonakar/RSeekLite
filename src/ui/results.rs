mod preview_rows;

use self::preview_rows::{PreviewRow, Previews};
use super::{bidi::visible_bidi, worker::ResultRequest};
use crate::{FileRow, search::Hit};
use slint::{Image, Model, ModelNotify, ModelTracker, Rgba8Pixel, SharedPixelBuffer};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    sync::{Arc, mpsc::Sender},
};

pub(super) const PAGE: usize = 48;

#[derive(Clone, Default)]
pub(super) struct Selection {
    ranges: BTreeMap<usize, usize>,
    all: bool,
    anchor: usize,
}
impl Selection {
    pub(super) fn has(&self, i: usize) -> bool {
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

pub(super) struct PageData {
    pub(super) hit: Hit,
    pub(super) pixels: Option<Arc<Vec<u8>>>,
}

pub(super) struct Rows {
    notify: ModelNotify,
    count: Cell<usize>,
    fingerprint: Cell<Option<u64>>,
    pages: RefCell<HashMap<usize, Vec<(Hit, FileRow)>>>,
    waiting: RefCell<HashSet<usize>>,
    sel: RefCell<Selection>,
    send: RefCell<Option<Sender<ResultRequest>>>,
    previews: RefCell<Previews>,
    preview_enabled: Cell<bool>,
}
impl Rows {
    pub(super) fn new() -> Self {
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
    pub(super) fn send(&self, request: ResultRequest) -> bool {
        self.send
            .borrow()
            .as_ref()
            .is_some_and(|tx| tx.send(request).is_ok())
    }

    pub(super) fn has_worker(&self) -> bool {
        self.send.borrow().is_some()
    }

    pub(super) fn set_worker(&self, sender: Sender<ResultRequest>) {
        self.send.replace(Some(sender));
    }

    pub(super) fn resend_waiting_pages(&self, count: usize) {
        let waiting = self.waiting.take();
        for start in waiting {
            if start < count {
                self.send(ResultRequest::Page(start));
            }
        }
    }

    pub(super) fn file_count(&self) -> usize {
        self.count.get()
    }

    pub(super) fn fingerprint(&self) -> Option<u64> {
        self.fingerprint.get()
    }

    pub(super) fn set_fingerprint(&self, fingerprint: u64) {
        self.fingerprint.set(Some(fingerprint));
    }

    pub(super) fn cached_hits(&self) -> Vec<(usize, Vec<Hit>)> {
        self.pages
            .borrow()
            .iter()
            .map(|(start, rows)| (*start, rows.iter().map(|(hit, _)| hit.clone()).collect()))
            .collect()
    }

    pub(super) fn select(&self, file: usize, ctrl: bool, shift: bool) {
        self.sel.borrow_mut().choose(file, ctrl, shift);
        if ctrl || shift {
            self.update_selection();
        }
    }

    pub(super) fn select_all(&self) {
        *self.sel.borrow_mut() = Selection {
            all: true,
            ..Default::default()
        };
        self.update_selection();
    }

    pub(super) fn is_selected(&self, file: usize) -> bool {
        self.sel.borrow().has(file)
    }

    pub(super) fn copy_selected(&self, name: bool) {
        self.send(ResultRequest::Copy(self.sel.borrow().clone(), name));
    }

    pub(super) fn stop_worker(&self) {
        if let Some(tx) = self.send.take() {
            tx.send(ResultRequest::Stop).ok();
        }
    }
    pub(super) fn reset(&self) {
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
    pub(super) fn size(&self, n: usize) {
        let old = self.count.replace(n);
        if n > old {
            let start = self.visual_row(old);
            self.notify.row_added(start, self.visual_row(n) - start);
        }
    }
    pub(super) fn page(&self, start: usize, items: Vec<PageData>) {
        let (changed, attached) = self.cache_page(start, items);
        if attached {
            self.notify.reset();
            return;
        }
        for i in changed {
            self.notify.row_changed(self.visual_row(i))
        }
    }
    fn cache_page(&self, start: usize, items: Vec<PageData>) -> (Range<usize>, bool) {
        self.waiting.borrow_mut().remove(&start);
        let values = items
            .into_iter()
            .map(|d| {
                let h = d.hit;
                let name = visible_bidi(&h.name);
                let parent = h.path.parent().unwrap_or(&h.path).to_string_lossy();
                let path = visible_bidi(&parent);
                let row = FileRow {
                    name: name.as_ref().into(),
                    path: path.as_ref().into(),
                    name_bidi: matches!(name, Cow::Owned(_)),
                    path_bidi: matches!(path, Cow::Owned(_)),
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
    pub(super) fn replace_results(
        &self,
        count: usize,
        fingerprint: Option<u64>,
        pages: Vec<(usize, Vec<PageData>)>,
    ) {
        self.count.set(count);
        self.fingerprint.set(fingerprint);
        self.pages.borrow_mut().clear();
        self.waiting.borrow_mut().clear();
        *self.sel.borrow_mut() = Default::default();
        self.previews.borrow_mut().detach_pages();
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
    pub(super) fn selected(&self, i: usize) -> Option<Hit> {
        self.pages
            .borrow()
            .get(&(i / PAGE * PAGE))?
            .get(i % PAGE)
            .map(|(h, _)| h.clone())
    }

    pub(super) fn request_page(&self, file: usize) {
        let start = file / PAGE * PAGE;
        if self.waiting.borrow_mut().insert(start) {
            self.send(ResultRequest::Page(start));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bidi_warnings_follow_displayed_fields_and_preserve_native_hits() {
        let cases = [
            ("photo\u{202E}gnp.exe", "photo[RLO]gnp.exe"),
            ("photo[RLO]gnp.exe", "photo[RLO]gnp.exe"),
        ];
        for (name, shown_name) in cases {
            for (folder, shown_folder) in [
                ("C:\\문서\u{2067}abc\u{2069}", "C:\\문서[RLI]abc[PDI]"),
                ("C:\\문서", "C:\\문서"),
            ] {
                let path = std::path::Path::new(folder).join(name);
                let hit = Hit {
                    id: 1,
                    name: name.into(),
                    native: path.as_os_str().to_owned(),
                    path,
                    directory: false,
                    size: None,
                    modified: None,
                };
                let rows = Rows::new();
                rows.set_preview_enabled(true);
                rows.size(1);
                rows.page(
                    0,
                    vec![PageData {
                        hit: hit.clone(),
                        pixels: None,
                    }],
                );
                rows.open_preview(0, hit.id, "Loading".into());
                for row in [rows.row_data(0).unwrap(), rows.sticky_preview(1).row] {
                    assert_eq!(row.name, shown_name);
                    assert_eq!(row.path, shown_folder);
                    assert_eq!(row.name_bidi, name != shown_name);
                    assert_eq!(row.path_bidi, folder != shown_folder);
                }
                assert!(rows.selected(0).unwrap() == hit);
            }
        }
    }

    #[test]
    fn filtering_replaces_the_result_count_and_first_page() {
        let data = |id, name: &str| PageData {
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
}
