use anyhow::Result;
use rustsync::{blocks, snapshots};
use std::fs;

#[test]
fn pinned_manifests_dedup_restore_and_release_only_the_last_reference() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    fs::create_dir(dir.join("資料"))?;
    fs::write(dir.join("資料/one.txt"), "original")?;
    fs::write(dir.join("two"), "original")?;
    fs::write(dir.join("empty"), "")?;
    let first = snapshots::create(dir)?;
    let hash = blake3::hash(b"original").to_string();
    let chunk = dir
        .join(".RustSync/blocks")
        .join(&hash[..2])
        .join(&hash[2..]);
    assert_eq!(fs::read(&chunk)?, b"original");
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3"))?;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM pragma_table_info('blocks') WHERE name='data'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    let second = snapshots::create(dir)?;
    let page = snapshots::list(dir, false, None)?;
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].digest, page.items[1].digest);
    assert_eq!((page.items[0].files, page.items[0].bytes), (3, 16));
    assert_eq!(blocks::inspect(dir)?.stored_bytes, 8);
    let check = blocks::verify(dir)?;
    assert_eq!(
        (check.objects, check.orphan_blocks, check.damaged),
        (2, 0, 0)
    );
    fs::write(dir.join("two"), "new edits")?;
    fs::remove_file(dir.join("資料/one.txt"))?;
    snapshots::remove(dir, first)?;
    assert!(snapshots::recover(dir, first).is_err());
    let dest = dir.join(snapshots::recover(dir, second)?);
    assert_eq!(fs::read(dest.join("two"))?, b"original");
    assert_eq!(fs::read(dest.join("資料/one.txt"))?, b"original");
    assert_eq!(fs::read(dest.join("empty"))?, b"");
    assert_eq!(fs::read(dir.join("two"))?, b"new edits");
    snapshots::remove(dir, second)?;
    assert_eq!(blocks::inspect(dir)?.blocks, 0);
    assert!(!chunk.exists());
    Ok(())
}

#[test]
fn corruption_does_not_publish_partial_tree_or_accept_bad_snapshots() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    fs::write(dir.join("a"), "first")?;
    fs::write(dir.join("z"), "last")?;
    let id = snapshots::create(dir)?;
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3"))?;
    let hash = blake3::hash(b"last").to_string();
    fs::write(
        dir.join(".RustSync/blocks")
            .join(&hash[..2])
            .join(&hash[2..]),
        [1],
    )?;
    assert!(snapshots::recover(dir, id).is_err());
    assert!(snapshots::create(dir).is_err());
    assert_eq!(snapshots::list(dir, false, None)?.items.len(), 1);
    assert_eq!(blocks::verify(dir)?.damaged, 1);
    db.execute(
        "UPDATE snapshot_entries SET path='../escape' WHERE path='a'",
        [],
    )?;
    assert!(snapshots::recover(dir, id).is_err());
    assert_eq!(blocks::verify(dir)?.damaged, 2);
    assert_eq!(fs::read_dir(dir)?.count(), 3);
    Ok(())
}

#[test]
fn cursor_does_not_repeat_entries_when_another_snapshot_arrives() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    fs::write(dir.join("file"), "shared")?;
    for _ in 0..51 {
        snapshots::create(dir)?;
    }
    let first = snapshots::list(dir, false, None)?;
    assert_eq!(first.items.len(), 50);
    snapshots::create(dir)?;
    let rest = snapshots::list(dir, false, first.next_before)?;
    assert_eq!(rest.items.len(), 1);
    assert_eq!(rest.items[0].id, 1);
    assert!(rest.next_before.is_none());
    assert!(snapshots::list(dir, true, None)?.items.is_empty());
    Ok(())
}

#[test]
fn export_is_scoped_to_the_snapshot_and_rejects_sync_destinations() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("share");
    let outside = temp.path().join("local");
    fs::create_dir_all(dir.join("nested"))?;
    fs::create_dir(&outside)?;
    fs::write(dir.join("nested/old.txt"), "original")?;
    fs::write(dir.join("new.txt"), "another")?;
    let id = snapshots::create(&dir)?;
    let files = snapshots::entries(&dir, id, None)?;
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].path, "nested/old.txt");
    assert_eq!(snapshots::entries(&dir, id, Some(&files[0].path))?.len(), 1);
    assert!(snapshots::export(&dir, id, None, &dir.join("nested")).is_err());
    assert!(snapshots::export(&dir, id, Some("../escape"), &outside).is_err());
    assert_eq!(fs::read_dir(&outside)?.count(), 0);
    fs::write(dir.join("nested/old.txt"), "changed")?;
    let result = outside.join(snapshots::export(
        &dir,
        id,
        Some("nested/old.txt"),
        &outside,
    )?);
    assert_eq!(fs::read(result.join("nested/old.txt"))?, b"original");
    assert!(!result.join("new.txt").exists());
    assert_eq!(fs::read(dir.join("nested/old.txt"))?, b"changed");
    let other = temp.path().join("other");
    fs::create_dir_all(other.join(".RustSync"))?;
    assert!(snapshots::export(&dir, id, None, &other).is_err());
    Ok(())
}

#[test]
fn compare_detects_same_length_edits_and_zero_byte_presence_without_writes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("a"), "abc")?;
    fs::write(dir.join("unchanged"), "same")?;
    fs::write(dir.join("empty"), "")?;
    let base = snapshots::create(dir)?;
    fs::write(dir.join("a"), "xyz")?;
    fs::rename(dir.join("empty"), dir.join("added"))?;
    let second = snapshots::create(dir)?;
    let stats = blocks::inspect(dir)?;
    for target in [None, Some(second)] {
        let report = snapshots::compare(dir, base, target)?;
        let page = report.page(0)?;
        let s = page.summary;
        assert_eq!((s.added, s.modified, s.removed, s.unchanged), (1, 1, 1, 1));
        assert_eq!(
            page.items
                .iter()
                .map(|x| (x.path.as_str(), x.before, x.after))
                .collect::<Vec<_>>(),
            [
                ("a", Some(3), Some(3)),
                ("added", None, Some(0)),
                ("empty", Some(0), None)
            ]
        );
        assert!(!page.more);
    }
    fs::write(dir.join("unsynced"), "not captured")?;
    assert_eq!(
        snapshots::compare(dir, base, None)?.page(0)?.summary.added,
        2
    );
    assert_eq!(
        snapshots::compare(dir, second, Some(base))?.page(0)?.items[1].before,
        Some(0)
    );
    assert_eq!(
        snapshots::compare(dir, base, Some(base))?
            .page(0)?
            .items
            .len(),
        0
    );
    assert_eq!(snapshots::list(dir, false, None)?.items.len(), 2);
    assert_eq!(blocks::inspect(dir)?.stored_bytes, stats.stored_bytes);
    assert_eq!(fs::read_to_string(dir.join("unsynced"))?, "not captured");
    Ok(())
}

#[test]
fn comparison_pages_are_stable_and_reject_damaged_manifests() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("base"), "unchanged")?;
    let id = snapshots::create(dir)?;
    for n in 0..103 {
        fs::write(dir.join(format!("file{n:03}")), "")?;
    }
    let report = snapshots::compare(dir, id, None)?;
    fs::write(dir.join("a"), "changed after comparison")?;
    assert_eq!(report.page(0)?.items.len(), 50);
    assert!(report.page(50)?.more);
    assert_eq!(report.page(50)?.items[0].path, "file050");
    assert_eq!(report.page(100)?.items.len(), 3);
    assert!(!report.page(100)?.more);
    assert!(report.page(usize::MAX).is_err());
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3"))?;
    db.execute("UPDATE snapshots SET digest='damaged'", [])?;
    assert!(snapshots::compare(dir, id, None).is_err());
    Ok(())
}

/// Local smoke benchmark. Probe SQLite writer availability without committing
/// changes. Timing is diagnostic only, never a CI pass/fail threshold.
#[test]
#[ignore = "creates a temporary 1000-file tree and measures lock contention"]
fn repeated_snapshot_writer_contention() -> Result<()> {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant},
    };
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    for group in 0..20 {
        let path = dir.join(format!("group-{group}"));
        fs::create_dir(&path)?;
        for item in 0..50 {
            fs::write(path.join(format!("file-{item}")), vec![item; 4096])?;
        }
    }
    let start = Instant::now();
    snapshots::create(dir)?;
    let first = start.elapsed();
    let db_path = dir.join(".RustSync/blocks.sqlite3");
    let stop = AtomicBool::new(false);
    let (elapsed, busy, samples) = std::thread::scope(|scope| -> Result<_> {
        let mut probe = rusqlite::Connection::open(&db_path)?;
        probe.busy_timeout(Duration::ZERO)?;
        let done = &stop;
        let handle = scope.spawn(move || -> Result<_> {
            let (mut busy, mut samples) = (0, 0);
            while !done.load(Ordering::Relaxed) {
                match probe.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
                    Ok(tx) => tx.rollback()?,
                    Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
                        busy += 1
                    }
                    Err(e) => return Err(e.into()),
                }
                samples += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok((busy, samples))
        });
        let start = Instant::now();
        let result = snapshots::create(dir);
        let elapsed = start.elapsed();
        stop.store(true, Ordering::Relaxed);
        let (busy, samples) = handle.join().unwrap()?;
        result?;
        Ok((elapsed, busy, samples))
    })?;
    let db = rusqlite::Connection::open(db_path)?;
    let rows: i64 = db.query_row("SELECT count(*) FROM snapshot_entries", [], |r| r.get(0))?;
    eprintln!(
        "1000 files, first={first:?}, repeat={elapsed:?}, writer busy={busy}/{samples}, path rows={rows}"
    );
    let entries = snapshots::list(dir, false, None)?.items;
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .all(|e| e.files == 1000 && e.bytes == 4_096_000)
    );
    assert_eq!(entries[0].digest, entries[1].digest);
    assert_eq!(blocks::inspect(dir)?.stored_bytes, 50 * 4096);
    Ok(())
}

#[test]
fn identical_snapshots_share_rows_and_deleting_each_owner_preserves_the_rest() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("a"), "original")?;
    fs::write(dir.join("z"), "different")?;
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(snapshots::create(dir)?);
    }
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3"))?;
    let count = || {
        db.query_row("SELECT count(*) FROM snapshot_entries", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    assert_eq!(count()?, 2);
    assert_eq!(blocks::inspect(dir)?.logical_bytes, 17 * 4);
    let order = [ids[1], ids[0], ids[2], ids[3]];
    for (index, id) in order.into_iter().enumerate() {
        snapshots::remove(dir, id)?;
        let left = (3 - index) as i64;
        assert_eq!(count()?, if left == 0 { 0 } else { 2 });
        let stats = blocks::inspect(dir)?;
        assert_eq!(stats.logical_bytes, 17 * left);
        assert_eq!(stats.stored_bytes, if left == 0 { 0 } else { 17 });
        let page = snapshots::list(dir, false, None)?;
        assert_eq!(page.items.len(), left as usize);
        for item in page.items {
            assert_eq!((item.files, item.bytes), (2, 17));
            assert_eq!(snapshots::entries(dir, item.id, Some("a"))?[0].path, "z");
            assert!(
                snapshots::compare(dir, item.id, None)?
                    .page(0)?
                    .items
                    .is_empty()
            );
        }
        assert_eq!(blocks::verify(dir)?.damaged, 0);
    }
    Ok(())
}

#[test]
fn older_manifest_database_remains_readable_and_upgrade_never_reuses_corrupt_data() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("doc"), "document")?;
    let first = snapshots::create(dir)?;
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3"))?;
    db.execute_batch("DROP TABLE snapshot_aliases; DROP INDEX snapshot_digest;")?;
    assert_eq!(blocks::verify(dir)?.damaged, 0);
    assert!(!db.table_exists(None, "snapshot_aliases")?);
    let second = snapshots::create(dir)?;
    assert_ne!(first, second);
    assert_eq!(snapshots::entries(dir, second, None)?[0].path, "doc");
    let hash = blake3::hash(b"document").to_string();
    fs::write(
        dir.join(".RustSync/blocks")
            .join(&hash[..2])
            .join(&hash[2..]),
        [1],
    )?;
    assert!(snapshots::create(dir).is_err());
    assert!(snapshots::recover(dir, second).is_err());
    assert_eq!(snapshots::list(dir, false, None)?.items.len(), 2);
    assert_eq!(blocks::verify(dir)?.damaged, 1);
    Ok(())
}

#[test]
fn corrupted_shared_reference_cannot_be_used_to_read_or_discard_another_tree() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("a"), "first")?;
    let owner = snapshots::create(dir)?;
    let alias = snapshots::create(dir)?;
    fs::write(dir.join("a"), "second")?;
    let other = snapshots::create(dir)?;
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3"))?;
    db.execute(
        "UPDATE snapshot_aliases SET owner=?1 WHERE snapshot=?2",
        [other, alias],
    )?;
    assert!(snapshots::entries(dir, alias, None).is_err());
    assert!(snapshots::recover(dir, alias).is_err());
    assert!(snapshots::remove(dir, other).is_err());
    assert_eq!(blocks::verify(dir)?.damaged, 1);
    for (id, value) in [(owner, "first"), (other, "second")] {
        let copy = dir.join(snapshots::recover(dir, id)?);
        assert_eq!(fs::read_to_string(copy.join("a"))?, value);
    }
    Ok(())
}
