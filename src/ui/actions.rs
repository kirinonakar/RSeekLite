use super::{
    State, error,
    search_inputs::{
        apply_saved_filter, clear_history, delete_saved_filter, flush_history, remember_history,
        save_current_filter, set_search_folder,
    },
    search_session::search,
    settings::{columns, display_path_input, path_input, setup},
    state,
    window::hide,
    worker::ResultRequest,
};
use crate::{MainWindow, mcp, ntfs, search::Hit, shell, tray};
use anyhow::{Context, Result, ensure};
use slint::{ComponentHandle, SharedString};
use std::{ffi::OsStr, path::Path, time::Duration};

pub(super) fn dispatch(id: SharedString) {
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
}

pub(super) fn select_row(s: &State, w: &MainWindow, i: i32, ctrl: bool, shift: bool) {
    w.set_plain_selection(!ctrl && !shift);
    s.rows.select(i as usize, ctrl, shift);
}

pub(super) fn move_file(s: &State, w: &MainWindow, delta: i32) {
    let count = s.rows.file_count();
    if count > 0 {
        let current = (w.get_current() + delta).clamp(0, count as i32 - 1);
        w.set_current(current);
        w.invoke_select_row(current, false, false);
        w.invoke_reveal_row(s.rows.visual_row(current as usize) as i32);
    }
}

pub(super) fn show_context(s: &State, w: &MainWindow, i: i32) {
    // Explorer-like: right-clicking outside the current selection selects that row,
    // while right-clicking a row that is already selected keeps the selection intact.
    let selected = s.rows.is_selected(i as usize);
    if !selected {
        w.set_plain_selection(true);
        s.rows.select(i as usize, false, false);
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
                w.window()
                    .dispatch_event(slint::platform::WindowEvent::PointerExited);
                error(result);
            }
        });
    });
}

pub(super) fn drag(s: &State, i: i32) {
    error(native(s, i as usize).and_then(|h| shell::context(&h.path, true)));
    // The OLE drag loop swallows the button release, so Slint keeps the row's touch area
    // grabbed, and a grabbed touch area eats wheel events instead of scrolling. Send the
    // Exit once this dispatch unwinds: the Moved handler that started the drag would
    // otherwise store its stale grab back over the reset state.
    slint::Timer::single_shot(Duration::ZERO, || {
        state(|s, w| {
            if !s.hidden.get() {
                w.window()
                    .dispatch_event(slint::platform::WindowEvent::PointerExited);
            }
        });
    });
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
                ensure!(
                    folder.to_str().is_some(),
                    "Index folder requires a Unicode path"
                );
                w.set_store_path(display_path_input(&folder).into());
            }
        }
        "open-repository" => shell::exec("open", OsStr::new(env!("CARGO_PKG_REPOSITORY")), None)?,
        "copy" | "name" => {
            s.rows.copy_selected(id == "name");
        }
        "export" => {
            if let Some(p) = shell::save_path()? {
                s.rows.send(ResultRequest::Export(p));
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
            s.rows.select_all();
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
