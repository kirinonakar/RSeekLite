use super::{State, bidi::visible_bidi, state};
use crate::{
    MainWindow, StickyPreview,
    content::{LineLimits, LineMatches},
    search::{self, Hit},
};
use anyhow::Result;
use slint::{Model, SharedString};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

fn preview_text(result: Result<LineMatches>, ko: bool) -> Vec<SharedString> {
    match result {
        Ok(result) if !result.lines.is_empty() => {
            let mut lines = result
                .lines
                .into_iter()
                .map(|line| {
                    let prefix = if line.omitted_start() { "…" } else { "" };
                    let suffix = if line.omitted_end { "…" } else { "" };
                    let at = match line.page {
                        Some(page) if ko => format!("페이지 {page}"),
                        Some(page) => format!("page {page}"),
                        None => line.line_number.to_string(),
                    };
                    let text = visible_bidi(&line.text);
                    format!("{at}: {prefix}{}{suffix}", text.replace('\t', "    ")).into()
                })
                .collect::<Vec<_>>();
            if result.truncated {
                lines.push(
                    if ko {
                        "나머지 일치 줄이 생략되었습니다"
                    } else {
                        "More matching lines omitted"
                    }
                    .into(),
                );
            }
            lines
        }
        Ok(_) => vec![
            if ko {
                "일치하는 줄이 없습니다"
            } else {
                "No matching lines"
            }
            .into(),
        ],
        Err(_) => vec![
            if ko {
                "파일의 일치 줄을 읽을 수 없습니다"
            } else {
                "Could not read matching lines"
            }
            .into(),
        ],
    }
}

fn preview_loading(w: &MainWindow) -> SharedString {
    if w.get_ko() {
        "일치 줄 검색 중…"
    } else {
        "Searching for matching lines…"
    }
    .into()
}

pub(super) fn set_preview_controls(s: &State, w: &MainWindow, enabled: bool) {
    s.rows.set_preview_enabled(enabled);
    w.set_content_previews(enabled);
    w.set_has_expanded_previews(enabled && s.rows.has_expanded_previews());
    w.set_sticky_preview(StickyPreview::default());
}

pub(super) fn schedule_visible_previews(s: &State) {
    if s.rows.previews_enabled() && !s.preview_timer.running() {
        s.preview_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(16),
            || {
                state(update_visible_previews);
            },
        );
    }
}

pub(super) fn keep_preview_scroll(s: &State, w: &MainWindow, update: impl FnOnce()) {
    if !s.rows.previews_enabled() {
        update();
        return;
    }
    let y = w.get_result_scroll_y();
    let first = w.get_first_visible_result_row().max(0) as usize;
    let file = s.rows.file_at_visual_row(first);
    let offset = first - s.rows.visual_row(file);
    update();
    if file < s.rows.file_count() {
        let start = s.rows.visual_row(file);
        let end = s.rows.visual_row(file + 1);
        let new_first = start + offset.min(end - start - 1);
        if new_first != first {
            w.invoke_restore_results_scroll(y, new_first as i32 - first as i32);
        }
    }
}

fn update_visible_previews(s: &State, w: &MainWindow) {
    if !s.rows.previews_enabled() {
        return;
    }
    w.set_has_expanded_previews(s.rows.has_expanded_previews());
    if s.hidden.get() || w.get_settings() {
        return;
    }
    let first = w.get_first_visible_result_row().max(0) as usize;
    w.set_sticky_preview(s.rows.sticky_preview(first));
    if !s.rows.all_previews() {
        return;
    }
    let end = (first + w.get_visible_result_rows().max(1) as usize).min(s.rows.row_count());
    for visual in first..end {
        if s.preview_workers.get() >= 4 {
            break;
        }
        let Some(file) = s.rows.waiting_preview_file(visual) else {
            continue;
        };
        if let Some(hit) = s.rows.selected(file) {
            if !hit.directory {
                let cancel = s.rows.open_preview(file, hit.id, preview_loading(w));
                spawn_preview(s, w, hit, cancel);
            }
        } else {
            s.rows.request_page(file);
        }
    }
}

pub(super) fn toggle_content_preview(s: &State, w: &MainWindow, file: i32) {
    if file < 0 || !s.rows.previews_enabled() {
        return;
    }
    let Some(hit) = s.rows.selected(file as usize).filter(|hit| !hit.directory) else {
        return;
    };
    keep_preview_scroll(s, w, || {
        if let Some(cancel) = s
            .rows
            .toggle_preview(file as usize, hit.id, preview_loading(w))
        {
            spawn_preview(s, w, hit, cancel);
        }
    });
    update_visible_previews(s, w);
}

pub(super) fn toggle_all_content_previews(s: &State, w: &MainWindow) {
    if !s.rows.previews_enabled() {
        return;
    }
    let first = w.get_first_visible_result_row().max(0) as usize;
    let file = s.rows.file_at_visual_row(first);
    s.rows.set_all_previews(!s.rows.has_expanded_previews());
    w.invoke_scroll_results_to_row(s.rows.visual_row(file) as i32);
    update_visible_previews(s, w);
}

fn spawn_preview(s: &State, w: &MainWindow, hit: Hit, cancel: Arc<AtomicBool>) {
    let filters = s.preview_filters.borrow().clone();
    let task_cancel = cancel.clone();
    s.preview_workers.set(s.preview_workers.get() + 1);
    let spawn = std::thread::Builder::new().spawn(move || {
        let limits = LineLimits {
            count: 50,
            line_bytes: 4096,
            total_bytes: 32 << 10,
            ..LineLimits::UNLIMITED
        };
        let result = std::panic::catch_unwind(|| {
            search::preview_lines(&hit.path, &filters, limits, &task_cancel)
        })
        .unwrap_or_else(|_| Err(anyhow::anyhow!("File parser failed unexpectedly")));
        let _ = slint::invoke_from_event_loop(move || {
            state(|s, w| {
                s.preview_workers.set(s.preview_workers.get() - 1);
                if !task_cancel.load(Ordering::Relaxed) {
                    keep_preview_scroll(s, w, || {
                        s.rows.finish_preview(
                            hit.id,
                            &task_cancel,
                            preview_text(result, w.get_ko()),
                        );
                    });
                }
                schedule_visible_previews(s);
            });
        });
    });
    if let Err(error) = spawn {
        s.preview_workers.set(s.preview_workers.get() - 1);
        s.rows
            .finish_preview(hit.id, &cancel, preview_text(Err(error.into()), w.get_ko()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::MatchLine;

    #[test]
    fn matching_lines_reveal_controls_and_keep_location_and_truncation() {
        let matches = LineMatches {
            lines: vec![MatchLine {
                line_number: 7,
                location: None,
                omitted_end: true,
                page: None,
                text: "문서\tphoto\u{202E}gnp.exe\u{202C}".into(),
                is_context: false,
                truncated: true,
            }],
            ..Default::default()
        };
        assert_eq!(
            preview_text(Ok(matches), true)[0],
            "7: 문서    photo[RLO]gnp.exe[PDF]…"
        );
    }
}
