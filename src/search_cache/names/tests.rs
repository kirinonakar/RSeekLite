use super::*;
use crate::{
    index,
    search::Options,
    search_cache::{View, tests::add},
};
use rusqlite::Connection;
use std::sync::atomic::AtomicBool;

#[test]
fn saved_directory_paths_share_parent_entries() {
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("index.db");
    let db = Connection::open(&path).unwrap();
    index::schema(&db).unwrap();
    index::finish(&db, false).unwrap();
    let root = add(&db, 0, r"C:\", 16);
    let upper = add(&db, root, "İstanbul", 16);
    let plain = add(&db, upper, "archive", 16);
    let nested = add(&db, plain, "ΣΟΣ", 16);
    let left = add(&db, nested, "README.txt", 0);
    let right = add(&db, upper, "README.txt", 0);

    let cancel = AtomicBool::default();
    let budget = 1024 * 1024;
    let original = Names::load(&db, 6, &cancel, budget).unwrap();
    original.prepare_path_order(&cancel);
    file::save(&path, 0, &original, &cancel).unwrap();
    let (_, mapped) = file::latest(&path, 0, budget).unwrap();
    assert!(mapped.prefixes.get().is_none());
    assert_eq!(mapped.directory_entries.len(), 5);
    let view = View {
        base: Arc::new(mapped),
        overlay: None,
        revision: 0,
    };
    let find = |query, sort, case| {
        let options = Options {
            sort,
            case,
            ..Default::default()
        };
        let query = Names::query(query, &options).unwrap();
        let mut hits = Vec::new();
        assert!(
            view.stream(&db, &query, &options, &cancel, 48, None, |id| {
                hits.push(id);
                Ok(())
            })
            .unwrap()
        );
        hits
    };
    assert_eq!(find("README", "path".into(), false), [left, right]);
    let mapped = &view.base;
    assert!(mapped.prefixes.get().is_none());
    assert_eq!(
        find(r"path:archive\ΣΟΣ\README", "name".into(), true),
        [left]
    );
    for id in [left, right] {
        let slot = mapped.entries[mapped.position(id).unwrap()].directory;
        assert_eq!(mapped.prefix(slot), original.prefix(slot));
        assert_eq!(mapped.original_prefix(slot), original.original_prefix(slot));
        assert_eq!(mapped.folded_prefix(slot), original.folded_prefix(slot));
    }
}
