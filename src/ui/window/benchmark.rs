use super::super::STATE;
use crate::{DriveChoice, MainWindow, config};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    cell::Cell,
    fs,
    io::Write,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

pub(super) fn start_special(w: &MainWindow, bench: Option<&str>) -> bool {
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
        return false;
    }
    true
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

pub(super) fn redraw_observer(
    w: &MainWindow,
    bench: Option<&str>,
    start: Instant,
    pass: usize,
) -> impl FnMut() + 'static {
    let mode = bench.map(str::to_owned);
    let trace = std::env::var_os("RSEEKLITE_BENCH_TRACE").map(PathBuf::from);
    let mut first_frame = true;
    let measured = Rc::new(Cell::new(0u32));
    let since = Rc::new(Cell::new(start));
    let weak = w.as_weak();
    move || {
        if mode.is_none() && trace.is_none() {
            return;
        }
        let page_ready = STATE.with(|s| {
            s.borrow()
                .as_ref()
                .is_some_and(|s| s.rows.selected(0).is_some())
        });
        let first = std::mem::take(&mut first_frame);
        if !first && !page_ready {
            return;
        }
        let (weak, mode, trace, measured, since) = (
            weak.clone(),
            mode.clone(),
            trace.clone(),
            measured.clone(),
            since.clone(),
        );
        // The zero-delay callback runs after winit dispatches this redraw to the Slint renderer.
        slint::Timer::single_shot(Duration::ZERO, move || {
            let Some(w) = weak.upgrade() else { return };
            let frames = measured.get();
            let report = |label: &str, t: Instant| {
                let item = serde_json::json!({
                    "stage": label,
                    "pass": pass,
                    "language": if w.get_ko() { "ko" } else { "en" },
                    "canvas_red": w.get_canvas_color().red(),
                    "name_header": w.get_columns().row_data(0).map(|c| c.label.to_string()),
                    "ms": t.elapsed().as_secs_f64() * 1000.,
                    "process": crate::benchmark::memory(),
                });
                if mode.is_some() {
                    println!("{item}");
                }
                if let Some(p) = &trace
                    && let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p)
                {
                    let _ = writeln!(f, "{item}");
                }
            };
            if first {
                report("window_frame", start);
                if mode.is_some() {
                    w.set_query("report".into());
                    w.invoke_search();
                }
            }
            if !page_ready {
                return;
            }
            if frames == 0 {
                report("first_result_frame", start);
            }
            if mode.is_none() {
                if frames == 0 {
                    measured.set(1);
                }
                return;
            }
            if frames >= 22 {
                return;
            }
            measured.set(frames + 1);
            if frames == 0 {
                since.set(Instant::now());
            }
            if frames < 20 {
                w.window().request_redraw();
                return;
            }
            if frames == 20 {
                report("20_redraws", since.get());
                if mode.as_deref() == Some("hide") {
                    let _ = w.hide();
                    let w = w.as_weak();
                    let clock = since.clone();
                    slint::Timer::single_shot(Duration::from_millis(350), move || {
                        if let Some(w) = w.upgrade() {
                            println!(
                                "{}",
                                serde_json::json!({"stage": "hidden", "process": crate::benchmark::memory()})
                            );
                            clock.set(Instant::now());
                            let _ = w.show();
                        }
                    });
                    return;
                }
            }
            if frames == 21 {
                report("reshown_frame", since.get());
            }
            let _ = slint::quit_event_loop();
        });
    }
}
