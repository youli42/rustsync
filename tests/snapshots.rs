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
    db.execute("UPDATE blocks SET data=x'01' WHERE data=x'6c617374'", [])?;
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
