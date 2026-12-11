use super::{
    State,
    bidi::visible_bidi,
    error,
    search_session::{SearchMode, start_search},
    state, strings,
};
use crate::{
    MainWindow,
    config::{Config, SavedFilter, SearchPreset},
};
use anyhow::Result;
use slint::{Model, SharedString};
use std::{path::PathBuf, time::Duration};

fn selected_entry(index: i32) -> Option<usize> {
    usize::try_from(index).ok()?.checked_sub(1)
}

pub(super) fn set_history(w: &MainWindow, entries: &[String]) {
    let choice = selected_entry(w.get_history_choice())
        .and_then(|i| w.get_history().row_data(i + 1))
        .and_then(|value| entries.iter().position(|entry| entry == value.as_str()))
        .map_or(0, |i| i as i32 + 1);
    w.set_history(strings(
        if w.get_ko() {
            "검색 기록"
        } else {
            "History"
        },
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

pub(super) fn remember_history(s: &State, w: &MainWindow, query: &str) -> Result<()> {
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

pub(super) fn clear_history(s: &State, w: &MainWindow) -> Result<()> {
    s.history_timer.stop();
    s.pending_history.take();
    let mut config = s.config.borrow().clone();
    if config.history.is_empty() {
        return Ok(());
    }
    config.history.clear();
    save_history(s, w, config)
}

pub(super) fn queue_history(s: &State, w: &MainWindow) {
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

pub(super) fn flush_history(s: &State, w: &MainWindow) -> Result<()> {
    s.history_timer.stop();
    if let Some(query) = s.pending_history.take()
        && let Err(e) = remember_history(s, w, &query)
    {
        s.pending_history.replace(Some(query));
        return Err(e);
    }
    Ok(())
}

pub(super) fn set_search_folder(s: &State, w: &MainWindow, folder: Option<PathBuf>) {
    let label = folder
        .as_deref()
        .map_or_else(SharedString::default, |path| {
            visible_bidi(&path.to_string_lossy()).as_ref().into()
        });
    w.set_search_folder(label);
    s.search_folder.replace(folder);
}

pub(super) fn apply_explorer_folder(s: &State, w: &MainWindow, folder: PathBuf) {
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
        return if ko {
            "기본 검색 조건"
        } else {
            "Default search"
        }
        .to_owned();
    }
    parts.join(" · ")
}

pub(super) fn set_saved_filters(w: &MainWindow, filters: &[SavedFilter], choice: i32) {
    let ko = w.get_ko();
    let labels: Vec<_> = filters
        .iter()
        .map(|filter| visible_bidi(&saved_filter_label(filter, ko)).into_owned())
        .collect();
    w.set_saved(strings(
        if ko {
            "저장한 필터"
        } else {
            "Saved filters"
        },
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

pub(super) fn save_current_filter(s: &State, w: &MainWindow) -> Result<()> {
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

pub(super) fn apply_saved_filter(s: &State, w: &MainWindow) {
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

pub(super) fn delete_saved_filter(s: &State, w: &MainWindow) -> Result<()> {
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
