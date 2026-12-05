mod benchmark;

use super::{
    STATE, State, actions, error,
    index_status::{load_engine_status, report_indexed_count, warm_index, watch_status},
    previews::{schedule_visible_previews, toggle_all_content_previews, toggle_content_preview},
    results::Rows,
    search_inputs::{apply_explorer_folder, flush_history, queue_history, remember_history},
    search_session::{SearchMode, release_search, search, start_search},
    settings::{resize_column, save, setup, sort_by_column},
    state,
};
use crate::{
    MainWindow,
    config::{self, Config, TRAY_RELEASE_SECONDS},
    index, ntfs,
    search_cache::Cache,
    shell, tray,
};
use anyhow::{Result, ensure};
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, StyledText};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) fn run(bench: Option<String>) -> Result<()> {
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
    let office_extensions = crate::content::OFFICE
        .split_whitespace()
        .collect::<Vec<_>>();
    w.set_office_extensions(filter_tooltip(&office_extensions, "."));
    w.set_development_folders(filter_tooltip(config::DEVELOPMENT_FOLDERS, ""));
    let rows = Rc::new(Rows::new());
    w.set_rows(rows.clone().into());
    setup(&w, c);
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
    w.on_action(actions::dispatch);
    w.on_save_config(|| state(|s, w| error(save(s, w))));
    w.on_record_query(|| {
        state(|s, w| {
            error(flush_history(s, w));
            error(remember_history(s, w, &w.get_query()));
        })
    });
    w.on_select_row(|i, ctrl, shift| state(|s, w| actions::select_row(s, w, i, ctrl, shift)));
    w.on_move_file(|delta| state(|s, w| actions::move_file(s, w, delta)));
    w.on_toggle_preview(|file| state(|s, w| toggle_content_preview(s, w, file)));
    w.on_toggle_all_previews(|| state(toggle_all_content_previews));
    w.on_visible_previews_changed(|| state(|s, _| schedule_visible_previews(s)));
    w.on_context(|i| state(|s, w| actions::show_context(s, w, i)));
    w.on_drag(|i| state(|s, _| actions::drag(s, i)));
    w.on_sorting(|i| state(|s, w| sort_by_column(s, w, i)));
    w.on_resizing(|i, d| state(|s, w| resize_column(s, w, i, d)));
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
    load_engine_status(&w)?;
    if let Some([x, y, width, height]) = c.geometry {
        w.window().set_size(slint::PhysicalSize::new(
            width.max(600) as u32,
            height.max(380) as u32,
        ));
        w.window().set_position(slint::PhysicalPosition::new(x, y));
    }
    if !benchmark::start_special(&w, bench) {
        observe_window(&w, bench, start, pass);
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

fn observe_window(w: &MainWindow, bench: Option<&str>, start: Instant, pass: usize) {
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};

    let hide_on_minimize = bench.is_none();
    let mut on_redraw = benchmark::redraw_observer(w, bench, start, pass);
    w.window().on_winit_window_event(move |window, event| {
        match event {
            WindowEvent::Resized(_) if hide_on_minimize && window.is_minimized() => {
                slint::Timer::single_shot(Duration::ZERO, || state(|s, w| error(hide(s, w))));
            }
            WindowEvent::RedrawRequested => on_redraw(),
            _ => {}
        }
        EventResult::Propagate
    });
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

pub(super) fn hide(s: &State, w: &MainWindow) -> Result<()> {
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
