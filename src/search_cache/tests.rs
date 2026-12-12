use super::*;
use crate::search::{self, FileFilter, Options};
use std::ffi::OsStr;

mod matching;
mod snapshots;

fn date_fixture() -> (i64, i64) {
    let test = search::values::dates("2025-06-10").unwrap();
    let search::values::Interval::Range { first, last, .. } = test.ranges[0] else {
        unreachable!()
    };
    (first, last + 1)
}

pub(super) fn add(db: &Connection, parent: i64, name: &str, attr: u32) -> i64 {
    index::put(db, parent, OsStr::new(name), attr, None, None, None).unwrap()
}
