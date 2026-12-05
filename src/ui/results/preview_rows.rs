use super::Rows;
use crate::{FileRow, StickyPreview, search::Hit};
use slint::{Model, SharedString};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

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
pub(super) struct Previews {
    entries: Vec<Expanded>,
    all: bool,
}

pub(super) enum PreviewRow {
    File,
    Waiting,
    Line(SharedString),
}

impl Previews {
    pub(super) fn detach_pages(&mut self) {
        for item in &mut self.entries {
            item.file = None;
        }
        self.layout();
    }

    fn stride(&self) -> usize {
        1 + usize::from(self.all)
    }

    pub(super) fn layout(&mut self) {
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

    pub(super) fn expanded(&self, file: usize) -> bool {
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

    pub(super) fn file_row(&self, visual: usize) -> (usize, PreviewRow) {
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

    pub(super) fn attach_page(&mut self, start: usize, values: &[(Hit, FileRow)]) -> bool {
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

impl Rows {
    pub(in crate::ui) fn previews_enabled(&self) -> bool {
        self.preview_enabled.get()
    }

    pub(in crate::ui) fn set_preview_enabled(&self, enabled: bool) {
        self.preview_enabled.set(enabled);
    }

    pub(in crate::ui) fn all_previews(&self) -> bool {
        self.previews.borrow().all
    }

    pub(in crate::ui) fn file_at_visual_row(&self, visual: usize) -> usize {
        self.previews.borrow().file_row(visual).0
    }

    pub(in crate::ui) fn waiting_preview_file(&self, visual: usize) -> Option<usize> {
        let (file, kind) = self.previews.borrow().file_row(visual);
        matches!(kind, PreviewRow::Waiting).then_some(file)
    }

    pub(in crate::ui) fn disable_previews(&self) {
        let enabled = self.preview_enabled.replace(false);
        self.previews.take();
        if enabled {
            self.notify.reset();
        }
    }

    pub(in crate::ui) fn visual_row(&self, file: usize) -> usize {
        self.previews.borrow().visual_row(file)
    }

    pub(in crate::ui) fn has_expanded_previews(&self) -> bool {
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

    pub(in crate::ui) fn sticky_preview(&self, visual: usize) -> StickyPreview {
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

    pub(in crate::ui) fn set_all_previews(&self, expand: bool) {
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

    pub(in crate::ui) fn open_preview(
        &self,
        file: usize,
        id: i64,
        loading: SharedString,
    ) -> Arc<AtomicBool> {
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

    pub(in crate::ui) fn toggle_preview(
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

    pub(in crate::ui) fn finish_preview(
        &self,
        id: i64,
        cancel: &Arc<AtomicBool>,
        lines: Vec<SharedString>,
    ) {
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

#[cfg(test)]
mod tests {
    use super::super::PageData;
    use super::*;

    #[test]
    fn matching_lines_expand_without_changing_file_selection_and_follow_reordered_files() {
        let rows = Rows::new();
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

    #[test]
    fn bulk_preview_uses_placeholders_and_sticks_to_the_current_file_group() {
        let data = |id, name: &str, directory| PageData {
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
            vec![(
                0,
                vec![data(1, "alpha.txt", false), data(2, "folder", true)],
            )],
        );
        rows.set_all_previews(true);
        assert!(rows.has_expanded_previews());
        assert!(rows.toggle_preview(0, 1, "Loading".into()).is_none());
        assert!(!rows.has_expanded_previews());
    }
}
