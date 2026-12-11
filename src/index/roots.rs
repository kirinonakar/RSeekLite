use super::*;

// Only the first signature field (the resolved roots) may differ. In particular,
// exclusions, stored metadata, the trigram setting and storage paths must match.
pub(super) fn compatible_roots(saved: Option<&str>, desired: &str) -> Option<Vec<PathBuf>> {
    let old: Vec<serde_json::Value> = serde_json::from_str(saved?).ok()?;
    let new: Vec<serde_json::Value> = serde_json::from_str(desired).ok()?;
    if old.get(1..)? != new.get(1..)? {
        return None;
    }
    serde_json::from_value(old.into_iter().next()?).ok()
}

pub(crate) fn drive_bit(path: &Path) -> u32 {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return 0;
    };
    match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            1 << (letter.to_ascii_uppercase() - b'A')
        }
        _ => 0,
    }
}

pub(crate) fn drive_changed(path: &Path, mask: u32) -> bool {
    drive_bit(path) & mask != 0
}

#[derive(Default)]
pub(crate) struct RootUpdate {
    pub retained: Vec<PathBuf>,
    pub attached: Vec<PathBuf>,
    pub not_ready: u32,
}

// Change membership atomically. Publish removable roots before traversing
// their contents so a slow device does not delay discovery of the drive.
pub(crate) fn update_roots(
    c: &Config,
    changed_drives: u32,
    periodic: &[PathBuf],
    mut progress: impl FnMut(&Path, u64),
) -> Result<Option<RootUpdate>> {
    let _lock = lock(c)?;
    let mut db = writer(c)?;
    if db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))? != VERSION {
        return Ok(None);
    }
    let desired = signature(c)?;
    let saved: Option<String> = db
        .query_row("SELECT value FROM meta WHERE key='signature'", [], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(old) = compatible_roots(saved.as_deref(), &desired) else {
        return Ok(None);
    };
    db.progress_handler(8192, Some(crate::watcher::stopping));
    let tx = db.transaction()?;
    let mut update = RootUpdate::default();
    for root in old {
        crate::watcher::check_stop()?;
        if c.targets.contains(&root) && !drive_changed(&root, changed_drives) {
            update.retained.push(root);
            continue;
        }
        // A disconnected drive is no longer in c.targets, so find() cannot
        // resolve it. Look up its stored root name without touching the volume.
        if let Some(id) = child(&tx, 0, root.as_os_str())? {
            tx.execute("DELETE FROM refs WHERE root=?", [id])?;
            tx.execute("DELETE FROM volume WHERE root=?", [id])?;
            remove(&tx, id)?;
        }
        tx.execute(
            "DELETE FROM meta WHERE key=?",
            [format!("source:{}", root.display())],
        )?;
    }
    for root in c.targets.iter().filter(|p| !update.retained.contains(p)) {
        crate::watcher::check_stop()?;
        ensure!(
            root.is_absolute(),
            "Expected absolute root: {}",
            root.display()
        );
        if excluded(c, root) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(root) else {
            update.not_ready |= drive_bit(root);
            continue;
        };
        if !meta.is_dir() || excluded_entry(c, root, meta.file_attributes()) {
            continue;
        }
        progress(root, 0);
        if periodic.contains(root) && meta.file_attributes() & 1024 == 0 {
            metadata_entry(&tx, c, 0, root.as_os_str(), &meta)?;
            tx.execute(
                "INSERT OR REPLACE INTO meta VALUES(?, 'Periodic directory scan')",
                [format!("source:{}", root.display())],
            )?;
            update.attached.push(root.clone());
            continue;
        }
        scan_root(&tx, c, root, crate::ntfs::ScanMethod::Directory, |n| {
            progress(root, n)
        })?;
        crate::ntfs::finish_initial(&tx, c, root, false)?;
    }
    tx.execute("UPDATE meta SET value=? WHERE key='signature'", [desired])?;
    crate::watcher::check_stop()?;
    tx.commit()?;
    Ok(Some(update))
}

#[cfg(test)]
#[test]
fn drive_changes_preserve_the_generation_and_do_not_scan_retained_roots() -> Result<()> {
    for trigram in [false, true] {
        let dir = tempfile::tempdir()?;
        let local = dir.path().join("internal");
        let usb = dir.path().join("usb");
        fs::create_dir(&local)?;
        fs::create_dir_all(usb.join("folder"))?;
        let kept = local.join("kept.txt");
        let added = usb.join("folder/portable.txt");
        fs::write(&kept, "local")?;
        fs::write(&added, "usb")?;
        let mut c = Config {
            targets: vec![local.clone()],
            index_dir: Some(dir.path().join("index")),
            trigram,
            ..Config::default()
        };
        rebuild(&c, crate::ntfs::ScanMethod::Directory, |_| {})?;
        let original = active(&c)?;
        let db = reader(&c)?;
        let id = find(&db, &c, &kept)?.unwrap();
        // This change should wait for the normal directory notification.
        fs::remove_file(&kept)?;
        c.targets.push(usb.clone());
        assert_eq!(generation_plan(&c)?, GenerationPlan::UpdateRoots);
        let mut scanned = Vec::new();
        let retained = update_roots(&c, 0, &[], |p, _| scanned.push(p.to_owned()))?;
        assert_eq!(retained.unwrap().retained, vec![local.clone()]);
        assert_eq!(scanned, [usb.clone()]);
        assert_eq!(active(&c)?, original);
        assert_eq!(find(&db, &c, &kept)?, Some(id));
        assert!(find(&db, &c, &added)?.is_some());
        let root = find(&db, &c, &usb)?.unwrap();
        let revision = search_revision(&db)?.unwrap();
        assert_eq!(revision, 3);
        assert_eq!(generation_plan(&c)?, GenerationPlan::Keep);
        let write = writer(&c)?;
        write.execute("INSERT INTO volume VALUES(?,1,2,3,'test')", [root])?;
        write.execute("INSERT INTO refs VALUES(?,1,?)", [root, root])?;
        drop(write);
        fs::rename(&usb, dir.path().join("disconnected"))?;
        c.targets.pop();
        assert_eq!(generation_plan(&c)?, GenerationPlan::UpdateRoots);
        update_roots(&c, 0, &[], |_, _| panic!("removal must not scan"))?.unwrap();
        assert_eq!(active(&c)?, original);
        assert_eq!(find(&db, &c, &kept)?, Some(id));
        assert_eq!(search_revision(&db)?, Some(revision + 3));
        assert_eq!(
            db.query_row("SELECT count(*) FROM files", [], |r| r.get::<_, i64>(0))?,
            2
        );
        assert_eq!(sources(&db)?.len(), 1);
        assert_eq!(
            db.query_row("SELECT count(*) FROM volume", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM refs", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert_eq!(generation_plan(&c)?, GenerationPlan::Keep);
        c.targets.push(usb);
        c.sizes = !c.sizes;
        assert_eq!(generation_plan(&c)?, GenerationPlan::MigrateOrRebuild);
        assert!(update_roots(&c, 0, &[], |_, _| unreachable!())?.is_none());
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn drive_swap_rolls_back_on_failure_and_allows_removing_the_last_root() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("drive");
    fs::create_dir(&root)?;
    let old = root.join("old.txt");
    let new = root.join("new.txt");
    fs::write(&old, "old")?;
    let mut c = Config {
        targets: vec![root.clone()],
        index_dir: Some(dir.path().join("index")),
        ..Config::default()
    };
    rebuild(&c, crate::ntfs::ScanMethod::Directory, |_| {})?;
    let db = writer(&c)?;
    let original = active(&c)?;
    let revision = search_revision(&db)?;
    fs::rename(&old, &new)?;
    db.execute_batch(
        "CREATE TRIGGER fail_swap BEFORE INSERT ON files
                      BEGIN SELECT raise(ABORT,'interrupted scan'); END;",
    )?;
    let mask = (1 << 26) - 1;
    assert!(update_roots(&c, mask, &[], |_, _| {}).is_err());
    assert_eq!(search_revision(&db)?, revision);
    assert!(find(&db, &c, &old)?.is_some());
    assert_eq!(sources(&db)?.len(), 1);
    db.execute_batch("DROP TRIGGER fail_swap")?;
    update_roots(&c, mask, &[], |_, _| {})?.unwrap();
    assert!(find(&db, &c, &old)?.is_none());
    assert!(find(&db, &c, &new)?.is_some());
    c.targets.clear();
    update_roots(&c, 0, &[], |_, _| unreachable!())?.unwrap();
    assert_eq!(active(&c)?, original);
    assert!(sources(&db)?.is_empty());
    assert_eq!(
        db.query_row("SELECT count(*) FROM files", [], |r| r.get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn drive_letter_before_mount_is_retried_without_waiting_for_periodic_scan() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("mount");
    let mut c = Config {
        index_dir: Some(dir.path().join("index")),
        ..Config::default()
    };
    rebuild(&c, crate::ntfs::ScanMethod::Directory, |_| {})?;
    c.targets.push(root.clone());
    let first = update_roots(&c, 0, &c.targets, |_, _| unreachable!())?.unwrap();
    assert_ne!(first.not_ready, 0);
    assert!(first.attached.is_empty());
    fs::create_dir(&root)?;
    let retry = update_roots(&c, first.not_ready, &c.targets, |_, _| {})?.unwrap();
    assert_eq!(retry.not_ready, 0);
    assert_eq!(retry.attached, [root]);
    Ok(())
}

#[cfg(test)]
#[test]
fn drive_masks_cover_subfolders_and_extended_paths_only_on_the_changed_drive() {
    let mask = 1 << (b'F' - b'A');
    for path in [r"F:\", r"f:\media", r"\\?\F:\media"] {
        assert!(drive_changed(Path::new(path), mask));
    }
    for path in [r"C:\", r"\\server\share"] {
        assert!(!drive_changed(Path::new(path), mask));
    }
}
