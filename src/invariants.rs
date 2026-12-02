use crate::{config, index, ntfs, search};
use std::{
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    sync::{Arc, atomic::AtomicBool},
};
#[test]
fn raw_names_and_parent_updates() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    index::schema(&db).unwrap();
    let root = index::put(&db, 0, r"C:\Root".as_ref(), 16, None, None, None).unwrap();
    let parent = index::put(&db, root, "Old".as_ref(), 16, None, None, None).unwrap();
    let name = OsString::from_wide(&[0xd800, 0x2e, 0x74]);
    let id = index::put(&db, parent, &name, 0, None, None, None).unwrap();
    index::finish(&db, true).unwrap();
    db.execute(
        "UPDATE files SET raw=?,name='New',fold='new' WHERE id=?",
        rusqlite::params![index::raw("New".as_ref()), parent],
    )
    .unwrap();
    assert_eq!(
        index::path(&db, id).unwrap(),
        std::path::Path::new(r"C:\Root\New").join(name)
    );
    let plan = search::plan(&db, "", &Default::default(), None).unwrap();
    assert!(
        search::stream(&db, &plan, Arc::new(AtomicBool::new(true)), |_| panic!(
            "cancelled row"
        ))
        .is_err()
    );
}
#[test]
fn usn_bounds_and_sequence_id() {
    let mut b = [0; 64];
    b[..4].copy_from_slice(&64u32.to_le_bytes());
    b[4] = 2;
    b[8..16].copy_from_slice(&0xffff000000000123u64.to_le_bytes());
    b[16] = 7;
    b[56] = 2;
    b[58] = 60;
    b[60] = b'x';
    ntfs::records(&b, |r| {
        assert_eq!((r.frn, r.parent), (0xffff000000000123, 7));
        assert_eq!(r.name, "x");
        Ok(())
    })
    .unwrap();
    for n in 1..64 {
        assert!(ntfs::records(&b[..n], |_| Ok(())).is_err());
    }
    b[58] = 63;
    assert!(ntfs::records(&b, |_| Ok(())).is_err());
}
#[test]
fn language_overrides_and_drive_defaults() {
    assert!(config::korean("system", true));
    assert!(!config::korean("system", false));
    assert!(config::korean("ko", false));
    assert!(!config::korean("en", true));
    let mut c = config::Config::default();
    c.resolve().unwrap();
    assert!(c.all_drives);
    let drive = config::drives().remove(0);
    assert!(c.targets.contains(&drive));
    c.excluded_drives.push(drive.clone());
    c.resolve().unwrap();
    assert!(!c.targets.contains(&drive));
}
