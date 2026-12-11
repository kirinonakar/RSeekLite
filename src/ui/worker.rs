mod store;

use self::store::{Icons, ResultSpool, id_at, load_page, sort_results};
use super::{
    State, localized_error, post,
    previews::{keep_preview_scroll, schedule_visible_previews, set_preview_controls},
    results::{PAGE, PageData, Selection},
    search_session::{finish_sort, request_sort, schedule_refresh},
};
use crate::{
    MainWindow,
    config::{self, Config},
    index,
    search::{self, Hit, Options},
    search_cache::{Cache, Names, Query, View},
    shell,
};
use anyhow::{Context, Result};
use rusqlite::Connection;
use std::{
    collections::HashMap,
    fs::File,
    hash::{Hash, Hasher},
    io::{BufWriter, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

pub(super) enum ResultRequest {
    Page(usize),
    Copy(Selection, bool),
    Export(PathBuf),
    Sort(SortRequest),
    ReplaceOrder(ResultSpool, SortOrder, u64),
    Stop,
}
#[derive(Clone, Copy)]
pub(super) struct SortOrder {
    pub(super) column: &'static str,
    pub(super) descending: bool,
}
pub(super) struct SortRequest {
    pub(super) order: SortOrder,
    pub(super) visible_rows: usize,
    pub(super) cancel: Arc<AtomicBool>,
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
    req: ResultRequest,
    icons: &mut Icons,
    generation: u64,
    cancel: &AtomicBool,
) -> Result<bool> {
    match req {
        ResultRequest::Stop => return Ok(false),
        ResultRequest::Sort(_) | ResultRequest::ReplaceOrder(..) => {
            unreachable!("Handled by the result worker")
        }
        ResultRequest::Page(start) => page(db, file, start, n, icons, generation)?,
        ResultRequest::Copy(sel, name) => {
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
        ResultRequest::Export(dest) => {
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
pub(super) struct Refresh {
    pub(super) sender: Sender<ResultRequest>,
    pub(super) cached: Vec<(usize, Vec<Hit>)>,
    pub(super) previous: Option<ResultView>,
}

#[derive(Clone)]
pub(super) struct ResultView {
    path: PathBuf,
    view: View,
    date_anchor: Option<chrono::NaiveDate>,
}

pub(super) enum ResultUpdate {
    Stream,
    Filter(Sender<ResultRequest>),
    Refresh(Refresh),
}

fn show_filtered_results(
    s: &State,
    w: &MainWindow,
    sender: Sender<ResultRequest>,
    n: usize,
    first: Vec<PageData>,
) {
    s.rows.set_worker(sender);
    set_preview_controls(s, w, !s.preview_filters.borrow().is_empty());
    w.set_current(-1);
    s.rows.replace_results(n, None, vec![(0, first)]);
    if let Some(order) = s.pending_sort.take() {
        request_sort(s, w, order);
    }
    w.invoke_scroll_results_to_top();
    schedule_visible_previews(s);
}

fn search_ids(
    db: &Connection,
    query: &str,
    options: &Options,
    cancel: &Arc<AtomicBool>,
    cache: Option<&Arc<Cache>>,
    parsed: Option<&Query>,
    mut emit: impl FnMut(Option<i64>) -> Result<()>,
) -> Result<(search::SearchStats, Option<ResultView>)> {
    let eligible = cache.zip(parsed);
    let mut ready = None;
    if let Some((cache, parsed)) = eligible {
        let publication = cache.publication();
        if let Some(view) = cache.begin(db)? {
            if view.stream(db, parsed, options, cancel, PAGE, None, |id| emit(Some(id)))? {
                return Ok((
                    search::SearchStats {
                        mapped: true,
                        ..Default::default()
                    },
                    Some(ResultView {
                        path: cache.path.clone(),
                        view,
                        date_anchor: parsed.date_anchor,
                    }),
                ));
            }
        } else {
            let cache = cache.clone();
            ready = Some(Box::new(move || cache.publication() != publication)
                as Box<dyn Fn() -> bool + Send>);
        }
    } else {
        db.execute_batch("BEGIN")?;
    }

    let plan = search::plan_cancellable(db, query, options, None, cancel)?;
    match search::stream_until_ready(
        db,
        &plan,
        cancel.clone(),
        ready,
        options.content.is_some(),
        &mut emit,
    ) {
        Ok((_, _, _, skipped)) => Ok((skipped, None)),
        Err(e)
            if !cancel.load(Ordering::Relaxed)
                && e.downcast_ref::<rusqlite::Error>()
                    .and_then(rusqlite::Error::sqlite_error_code)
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
                return Ok((
                    search::SearchStats {
                        mapped: true,
                        ..Default::default()
                    },
                    Some(ResultView {
                        path: cache.path.clone(),
                        view,
                        date_anchor: parsed.date_anchor,
                    }),
                ));
            }
            let plan = search::plan_cancellable(db, query, options, None, cancel)?;
            let (_, _, _, skipped) =
                search::stream(db, &plan, cancel.clone(), |id| emit(Some(id)))?;
            Ok((skipped, None))
        }
        Err(e) => Err(e),
    }
}

pub(super) fn worker(
    c: Config,
    q: String,
    opt: Options,
    mut generation: u64,
    cancel: Arc<AtomicBool>,
    rx: Receiver<ResultRequest>,
    update: ResultUpdate,
    cache: Option<Arc<Cache>>,
) -> Result<()> {
    let start = Instant::now();
    let _cleanup = index::ReaderCleanup(&c);
    let (path, db) = index::active_reader(&c)?;
    let cache = cache.filter(|cache| cache.path == path);
    if let Some(cache) = &cache
        && cache.retry_due()
    {
        cache.warm(c.clone(), super::index_status::report_indexed_count);
    }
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
                post(generation, move |s, w| {
                    show_filtered_results(s, w, sender, count, first)
                });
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
                    ResultRequest::Page(_) => {
                        task(
                            &db,
                            &spool.file,
                            published,
                            req,
                            &mut icons,
                            generation,
                            &cancel,
                        )?;
                    }
                    ResultRequest::Stop => anyhow::bail!("Cancelled"),
                    _ => later.push(req),
                }
            }
        }
        Ok(())
    };
    let (stats, view) = search_ids(
        &db,
        &q,
        &opt,
        &cancel,
        cache.as_ref(),
        parsed.as_ref(),
        emit,
    )?;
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
            let same = s.rows.file_count() == n && s.rows.fingerprint() == Some(fingerprint);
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
            s.rows.set_worker(refresh.sender);
            s.rows.resend_waiting_pages(n);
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
            s.rows
                .replace_results(n, Some(fingerprint), vec![(0, first)]);
        } else {
            s.rows.size(n);
        }
        schedule_visible_previews(s);
        s.rows.set_fingerprint(fingerprint);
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
                if stats.skipped > 0 {
                    format!(
                        "   ·   {} {}{}",
                        stats.skipped,
                        if w.get_ko() {
                            "개 읽기 생략"
                        } else {
                            "skipped"
                        },
                        if stats.timed_out == 0 {
                            String::new()
                        } else if w.get_ko() {
                            format!(" (시간 초과 {}개)", stats.timed_out)
                        } else {
                            format!(" ({} timed out)", stats.timed_out)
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
            ResultRequest::Sort(request) => {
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
                            s.rows.send(ResultRequest::ReplaceOrder(
                                sorted.spool,
                                request.order,
                                next,
                            ));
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
            ResultRequest::ReplaceOrder(sorted, sorted_by, next) => {
                spool = sorted;
                order = (sorted_by.column, sorted_by.descending);
                generation = next;
            }
            _ => match task(&db, &spool.file, n, req, &mut icons, generation, &cancel) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => post(generation, move |_, w| {
                    w.set_status(localized_error(w, &e).into())
                }),
            },
        }
    }
    Ok(())
}
