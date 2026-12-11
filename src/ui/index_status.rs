use super::{
    State,
    bidi::visible_bidi,
    search_session::{has_file_search, schedule_refresh},
    state,
};
use crate::{MainWindow, config, index, search_cache::Cache};
use anyhow::Result;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::Connection;
use slint::SharedString;
use std::{fs, sync::Arc};

pub(super) fn clear_cache(s: &State) {
    if let Some(cache) = s.cache.take() {
        cache.stop();
    }
}

pub(super) fn warm_index(s: &State) {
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

pub(super) fn report_indexed_count(cache: &Arc<Cache>, count: u64, db: &Connection) {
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

pub(super) fn watch_status() -> Result<RecommendedWatcher> {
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
    w.set_engine_status(visible_bidi(&msg).as_ref().into());
}

pub(super) fn load_engine_status(w: &MainWindow) -> Result<()> {
    engine_text(
        w,
        &fs::read_to_string(config::home()?.join("engine.txt")).unwrap_or_default(),
    );
    Ok(())
}
