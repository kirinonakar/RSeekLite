mod actions;
mod bidi;
mod index_status;
mod previews;
mod results;
mod search_inputs;
mod search_session;
mod settings;
mod window;
mod worker;

pub(crate) use window::run;

use self::{
    results::Rows,
    worker::{ResultView, SortOrder},
};
use crate::{MainWindow, config::Config, content, search_cache::Cache};
use anyhow::Result;
use slint::{ModelRc, SharedString, VecModel};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{Arc, atomic::AtomicBool},
};

struct State {
    ui: slint::Weak<MainWindow>,
    rows: Rc<Rows>,
    config: RefCell<Config>,
    search_folder: RefCell<Option<PathBuf>>,
    cache: RefCell<Option<Arc<Cache>>>,
    result_view: RefCell<Option<ResultView>>,
    generation: Cell<u64>,
    cancel: RefCell<Arc<AtomicBool>>,
    preview_filters: RefCell<Arc<[content::Filter]>>,
    preview_timer: slint::Timer,
    preview_workers: Cell<usize>,
    debounce: slint::Timer,
    history_timer: slint::Timer,
    pending_history: RefCell<Option<SharedString>>,
    refresh_timer: slint::Timer,
    searching: Cell<bool>,
    refreshing: RefCell<Option<Arc<AtomicBool>>>,
    sorting: RefCell<Option<Arc<AtomicBool>>>,
    pending_sort: Cell<Option<SortOrder>>,
    refresh_again: Cell<bool>,
    idle: slint::Timer,
    release: slint::Timer,
    hidden: Cell<bool>,
}

thread_local! {
    static STATE: RefCell<Option<Rc<State>>> = const { RefCell::new(None) };
}

fn state(f: impl FnOnce(&State, &MainWindow)) {
    let s = STATE.with(|v| v.borrow().clone());
    if let Some(s) = s
        && let Some(w) = s.ui.upgrade()
    {
        f(&s, &w);
    }
}
fn post(generation: u64, cb: impl FnOnce(&State, &MainWindow) + Send + 'static) {
    slint::invoke_from_event_loop(move || {
        state(|s, w| {
            if s.generation.get() == generation {
                cb(s, w)
            }
        })
    })
    .ok();
}
fn localized_error(w: &MainWindow, e: &anyhow::Error) -> String {
    let msg = format!("{e:#}");
    let msg = bidi::visible_bidi(&msg);
    if !w.get_ko() {
        return msg.into_owned();
    }
    for (en, ko) in [
        ("Select a loaded result", "검색 결과를 선택하세요"),
        (
            "File or folder no longer exists",
            "파일 또는 폴더가 이동되었거나 삭제되었습니다",
        ),
        ("Unclosed quote", "검색어의 따옴표를 닫아 주세요"),
        ("Missing operand", "검색 조건을 입력하세요"),
        (
            "Enter extensions separated by semicolons",
            "확장자를 세미콜론으로 구분해 입력하세요 (예: txt;md;log)",
        ),
        (
            "Use absolute indexing paths",
            "검색 대상과 제외 경로는 절대 경로로 입력하세요",
        ),
        (
            "Enter absolute paths or separate folder and file names",
            "제외 항목은 절대 경로 또는 폴더·파일 이름으로 입력하세요",
        ),
        (
            "Index folder requires a Unicode path",
            "색인 저장 폴더는 유니코드 경로만 사용할 수 있습니다",
        ),
        (
            "Index path must be absolute",
            "색인 저장 폴더는 절대 경로를 사용하세요",
        ),
        (
            "Index folder does not exist",
            "색인 저장 폴더를 찾을 수 없습니다",
        ),
        (
            "Could not update the File Explorer context menu",
            "탐색기 우클릭 메뉴를 변경할 수 없습니다",
        ),
        ("Index unavailable", "인덱스를 준비하고 있습니다"),
        ("Invalid shortcut", "단축키 형식을 확인하세요"),
        (
            "Use a modifier and key",
            "보조 키와 일반 키를 함께 지정하세요",
        ),
        ("regex parse error", "정규식 구문 오류"),
    ] {
        if msg.starts_with(en) {
            return if en == "regex parse error" {
                msg.replacen(en, ko, 1)
            } else {
                ko.to_owned()
            };
        }
    }
    format!("오류 · {msg}")
}

fn error(res: Result<()>) {
    if let Err(e) = res {
        state(|_, w| w.set_status(localized_error(w, &e).into()));
    }
}

fn strings(label: &str, v: &[String]) -> ModelRc<SharedString> {
    Rc::new(VecModel::from(
        std::iter::once(label)
            .chain(v.iter().map(String::as_str))
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
    .into()
}
