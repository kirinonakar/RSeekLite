use super::{
    State,
    index_status::clear_cache,
    localized_error, post,
    previews::set_preview_controls,
    state,
    worker::{Refresh, ResultRequest, ResultUpdate, SortOrder, SortRequest, worker},
};
use crate::{
    MainWindow,
    search::{self, ContentSearch, FileFilter, Options},
};
use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

#[derive(Clone, Copy)]
pub(super) enum SearchMode {
    Query,
    Filter { typing: bool },
    Refresh,
}

pub(super) fn search(s: &State, w: &MainWindow) {
    start_search(s, w, SearchMode::Query);
}

pub(super) fn start_search(s: &State, w: &MainWindow, mode: SearchMode) {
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
pub(super) fn has_file_search(w: &MainWindow) -> bool {
    !w.get_search_folder().is_empty()
        || w.get_filter_text()
        || w.get_filter_office()
        || w.get_filter_pdf()
        || w.get_filter_custom()
        || !w.get_query().trim().is_empty()
}
pub(super) fn schedule_refresh(s: &State) {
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
                        if s.rows.fingerprint().is_some() {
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
        incremental: true,
        document_cache_mib: Some(c.document_cache_mib()),
        document_timeout_seconds: Some(c.document_timeout_seconds),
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
        let refresh = Refresh {
            sender: tx,
            cached: s.rows.cached_hits(),
            previous: s.result_view.borrow().clone(),
        };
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
        s.rows.set_worker(tx);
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
    let delay = if cache.is_some() && opt.content.is_none() {
        18
    } else {
        35
    };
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
                        if matches!(mode, SearchMode::Filter { .. }) && !s.rows.has_worker() {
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
        s.debounce.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(delay),
            spawn,
        );
    }
}

pub(super) fn finish_sort(s: &State) {
    s.sorting.take();
    if s.refresh_again.replace(false) {
        schedule_refresh(s);
    }
}

pub(super) fn request_sort(s: &State, w: &MainWindow, order: SortOrder) {
    cancel_work(&s.sorting);
    if !s.rows.has_worker() {
        s.pending_sort.set(s.searching.get().then_some(order));
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let req = ResultRequest::Sort(SortRequest {
        order,
        visible_rows: w.get_visible_result_rows().max(1) as usize,
        cancel: cancel.clone(),
    });
    if s.rows.send(req) {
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

pub(super) fn release_search(s: &State, w: &MainWindow) {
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
