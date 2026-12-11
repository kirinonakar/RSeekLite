use super::{
    State,
    index_status::{clear_cache, load_engine_status, warm_index},
    search_inputs::{set_history, set_saved_filters},
    search_session::{request_sort, search},
    strings,
    worker::SortOrder,
};
use crate::{
    Column, DriveChoice, FolderChoice, MainWindow,
    config::{self, Config, TRAY_RELEASE_SECONDS},
    index, shell, tray,
};
use anyhow::{Result, ensure};
use slint::{Model, ModelRc, SharedString, VecModel};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
};

const SORT_COLUMNS: [&str; 4] = ["name", "path", "size", "date"];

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
pub(super) fn columns(w: &MainWindow, c: &Config) {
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

pub(super) fn path_input(text: &str) -> &str {
    let path = text.trim();
    path.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(path)
}

pub(super) fn display_path_input(path: &Path) -> String {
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
    assert_eq!(
        path_input(&display_path_input(extended)),
        extended.to_str().unwrap()
    );
}

pub(super) fn setup(w: &MainWindow, c: &Config) {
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
    w.set_document_timeout_seconds(c.document_timeout_seconds.max(1).to_string().into());
    w.set_icon_cache(c.icon_cache.to_string().into());
    w.set_threads(c.threads.to_string().into());
    w.set_retention(c.retention().to_string().into());
    w.set_checkpoint(c.checkpoint_pages.to_string().into());
    set_history(w, &c.history);
    set_saved_filters(w, &c.filters, w.get_saved_choice());
    columns(w, c);
}
pub(super) fn save(s: &State, w: &MainWindow) -> Result<()> {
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
    ensure!(
        c.document_cache_mib <= Config::MAX_DOCUMENT_CACHE_MIB,
        "Document text cache must be between 0 and {} MiB",
        Config::MAX_DOCUMENT_CACHE_MIB
    );
    c.document_timeout_seconds = w
        .get_document_timeout_seconds()
        .trim()
        .parse::<u32>()?
        .max(1);
    c.icon_cache = w.get_icon_cache().parse::<usize>()?.clamp(1, 2048);
    c.threads = w.get_threads().parse::<u32>()?.clamp(1, 8);
    c.retain_seconds = w
        .get_retention()
        .parse::<u32>()?
        .clamp(TRAY_RELEASE_SECONDS, 600);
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
    let reindex =
        index::signature(&old)? != index::signature(&c)? || old.index_store != c.index_store;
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
    load_engine_status(w)?;
    tray::signal(if reindex { "reload" } else { "preferences" })?;
    if cache_mode_changed {
        clear_cache(s);
    }
    warm_index(s);
    search(s, w);
    Ok(())
}

pub(super) fn sort_by_column(s: &State, w: &MainWindow, i: i32) {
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
}

pub(super) fn resize_column(s: &State, w: &MainWindow, i: i32, d: f32) {
    let mut c = s.config.borrow_mut();
    c.widths[i as usize] = (c.widths[i as usize] + d.round() as i32).clamp(48, 1600);
    let m = w.get_columns();
    if let Some(mut col) = m.row_data(i as usize) {
        col.width = c.widths[i as usize] as f32;
        m.set_row_data(i as usize, col);
    }
}
