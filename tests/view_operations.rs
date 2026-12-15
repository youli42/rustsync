use anyhow::Result;
use rustsync::{FolderReplica, Receiver, ShareCodeKind, StorageKind, SyncMode, blocks, snapshots};
use std::{collections::BTreeMap, fs};

fn hash(s: &str) -> String {
    blake3::hash(s.as_bytes()).to_string()
}

#[tokio::test]
async fn projection_events_require_exact_sources_and_independent_confirmation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let device = Receiver::open_device(&root.join("device"))?;
    let work = root.join("packed");
    let view = root.join("view");
    fs::create_dir(&work)?;
    fs::create_dir(&view)?;
    for p in ["one", "two", "third"] {
        fs::write(work.join(p), "same")?;
    }
    let repo = FolderReplica::open(&device, &work)?;
    repo.initialize_files()?;
    let key = repo.create_repository().await?;
    repo.rebuild_storage(StorageKind::Blocks)?;
    let same = hash("same");
    // Identical bytes are not a file identity. Never replace another live path.
    for dst in [
        "two",
        "TWO",
        "two/file",
        "../bad",
        ".RustSync/hidden",
        "one/nested",
    ] {
        assert!(
            repo.move_view_file("one", dst, &same).await.is_err(),
            "{dst}"
        );
    }
    assert!(
        repo.move_view_file("one", "new", &hash("other"))
            .await
            .is_err()
    );
    assert_eq!(repo.index()?.unwrap().files.len(), 3);
    repo.move_view_file("one", "new", &same).await?;
    assert_eq!(repo.view_moves()?["new"], ("one".into(), same.clone()));
    repo.finish_view_moves()?;
    repo.move_view_file("new", "nested/名字", &same).await?;
    repo.sync(&key, true, true).await?;
    let index = repo.index()?.unwrap();
    assert_eq!(index.files.len(), 3);
    assert!(
        index
            .files
            .iter()
            .any(|f| f.path == "nested/名字" && f.local)
    );
    assert!(index.files.iter().any(|f| f.path == "two" && f.local));
    assert!(
        repo.observe_view_deletes(&view, &BTreeMap::new())?
            .is_empty()
    );
    let reports = BTreeMap::from([("two".into(), same.clone()), ("third".into(), same.clone())]);
    let mut tickets = repo.observe_view_deletes(&view, &reports)?;
    assert_eq!(tickets.len(), 2);
    assert!(repo.rebuild_storage(StorageKind::Files).is_err());
    drop(repo);
    let repo = FolderReplica::open(&device, &work)?;
    assert_eq!(repo.view_deletes()?, tickets);
    repo.resolve_view_deletes(&view, &tickets, false).await?;
    assert_eq!(repo.index()?.unwrap().files.len(), 3);
    let repeated = repo.observe_view_deletes(&view, &reports)?;
    assert_ne!(tickets, repeated);
    assert!(
        repo.resolve_view_deletes(&view, &tickets, true)
            .await
            .is_err()
    );
    tickets = repeated;
    // Replacing a pending path must abort the complete batch, including peers
    // with matching content in the same confirmation.
    fs::write(view.join("two"), "unsaved")?;
    assert!(
        repo.resolve_view_deletes(&view, &tickets, true)
            .await
            .is_err()
    );
    assert_eq!(fs::read(view.join("two"))?, b"unsaved");
    assert_eq!(repo.index()?.unwrap().files.len(), 3);
    let next = repo.observe_view_deletes(&view, &BTreeMap::new())?;
    assert_eq!(next.len(), 1);
    assert!(next.contains_key("third"));
    let edit = root.join("editor");
    fs::write(&edit, "new bytes")?;
    repo.commit_view_file("third", Some(&same), fs::File::open(&edit)?)?;
    assert!(repo.resolve_view_deletes(&view, &next, true).await.is_err());
    assert!(
        repo.observe_view_deletes(&view, &BTreeMap::new())?
            .is_empty()
    );
    assert!(repo.observe_view_deletes(&view, &reports)?.is_empty());
    assert_eq!(repo.index()?.unwrap().files.len(), 3);
    Ok(())
}

// 在单独的函数中构造并装箱同步 Future，避免多次 await 的大型临时值占满测试线程栈。
fn sync(
    replica: &FolderReplica,
    key: &str,
    backup_deleted: bool,
    force: bool,
) -> impl Future<Output = Result<rustsync::FolderSyncReport>> {
    Box::pin(replica.sync(key, backup_deleted, force))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn move_online_only_then_confirm_deletion_and_recover_across_devices() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let a = Receiver::open_device(&root.join("a"))?;
    let b = Receiver::open_device(&root.join("b"))?;
    let addr = "127.0.0.1:0".parse()?;
    let _a = a.start_peer(addr).await?;
    let _b = b.start_peer(addr).await?;
    let src = root.join("src");
    let dst = root.join("dst");
    let view = root.join("view");
    for p in [&src, &dst, &view] {
        fs::create_dir(p)?;
    }
    fs::write(src.join("shared.txt"), "remote")?;
    let fa = FolderReplica::open(&a, &src)?;
    fa.initialize_files()?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    let fb = FolderReplica::open(&b, &dst)?;
    fb.initialize_files()?;
    fb.set_sync_mode(SyncMode::Selective)?;
    fb.join_repository(&fa.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    let _sb = fb.serve();
    fb.rebuild_storage(StorageKind::Blocks)?;
    sync(&fb, &key, true, false).await?;
    assert!(!fb.index()?.unwrap().files[0].local);
    let hash = hash("remote");
    let target = "docs/renamed.txt";
    fb.move_view_file("shared.txt", target, &hash).await?;
    sync(&fb, &key, true, false).await?;
    sync(&fa, &key, true, true).await?;
    assert!(!src.join("shared.txt").exists());
    assert_eq!(fs::read(src.join(target))?, b"remote");
    let events = BTreeMap::from([(target.to_owned(), hash)]);
    let ticket = fb.observe_view_deletes(&view, &events)?;
    assert_eq!(ticket.len(), 1);
    sync(&fb, &key, true, false).await?;
    sync(&fa, &key, true, true).await?;
    assert!(src.join(target).exists());
    fb.set_backup_deleted(false)?;
    fb.resolve_view_deletes(&view, &ticket, true).await?;
    sync(&fb, &key, false, false).await?;
    sync(&fa, &key, true, true).await?;
    assert!(!src.join(target).exists());
    assert!(fb.view_deletes()?.is_empty());
    assert!(fb.index()?.unwrap().files.is_empty());
    let trash = snapshots::list(&dst, true, None)?;
    assert_eq!(trash.items.len(), 1);
    let dest = dst.join(snapshots::recover(&dst, trash.items[0].id)?);
    assert_eq!(fs::read(dest.join(target))?, b"remote");
    assert_eq!(blocks::verify(&dst)?.damaged, 0);
    Ok(())
}

#[tokio::test]
async fn corrupt_last_file_rolls_back_whole_trash_batch_before_publish() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("repo");
    let view = tmp.path().join("view");
    fs::create_dir(&work)?;
    fs::create_dir(&view)?;
    let dev = Receiver::open_device(&tmp.path().join("state"))?;
    let repo = FolderReplica::open(&dev, &work)?;
    repo.initialize_files()?;
    fs::write(work.join("a"), "first")?;
    fs::write(work.join("z"), "last")?;
    repo.create_repository().await?;
    repo.rebuild_storage(StorageKind::Blocks)?;
    let reports = BTreeMap::from([("a".into(), hash("first")), ("z".into(), hash("last"))]);
    let tickets = repo.observe_view_deletes(&view, &reports)?;
    let db = rusqlite::Connection::open(work.join(".RustSync/blocks.sqlite3"))?;
    assert_eq!(
        db.execute(
            "UPDATE blocks SET data=?1 WHERE hash=?2",
            rusqlite::params![b"lost", hash("last")]
        )?,
        1
    );
    assert!(
        repo.resolve_view_deletes(&view, &tickets, true)
            .await
            .is_err()
    );
    assert_eq!(repo.view_deletes()?, tickets);
    assert_eq!(repo.index()?.unwrap().files.len(), 2);
    assert!(snapshots::list(&work, true, None)?.items.is_empty());
    db.execute(
        "UPDATE blocks SET data=?1 WHERE hash=?2",
        rusqlite::params![b"last", hash("last")],
    )?;
    repo.resolve_view_deletes(&view, &tickets, true).await?;
    assert!(repo.index()?.unwrap().files.is_empty());
    assert_eq!(snapshots::list(&work, true, None)?.items.len(), 2);
    assert!(repo.view_deletes()?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signed_subtrees_conflicts_and_recovery_on_two_devices() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let a = Receiver::open_device(&root.join("a"))?;
    let b = Receiver::open_device(&root.join("b"))?;
    let addr = "127.0.0.1:0".parse()?;
    let _a = a.start_peer(addr).await?;
    let _b = b.start_peer(addr).await?;
    let src = root.join("src");
    let dst = root.join("dst");
    let view = root.join("view");
    for p in [&src, &dst, &view] {
        fs::create_dir(p)?;
    }
    fs::create_dir_all(src.join("资料/空/二级"))?;
    fs::write(src.join("资料/file"), "remote")?;
    let fa = FolderReplica::open(&a, &src)?;
    fa.initialize_files()?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    let fb = FolderReplica::open(&b, &dst)?;
    fb.initialize_files()?;
    fb.set_sync_mode(SyncMode::Selective)?;
    fb.join_repository(&fa.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    let _sb = fb.serve();
    fb.rebuild_storage(StorageKind::Blocks)?;
    sync(&fb, &key, true, false).await?;
    let versions = || Ok::<_, anyhow::Error>(fb.cloud_index()?.unwrap().directory_versions);
    let first = versions()?["资料"].clone();
    fb.create_view_directories(&["目标/保留".to_owned(), "批量/空".into()].into())?;
    for target in ["目标", "目标/保留", "资料/内部", "../escape"] {
        assert!(
            fb.move_view_directory("资料", target, &first)
                .await
                .is_err()
        );
    }
    fb.move_view_directory("资料", "目标/新名", &first).await?;
    sync(&fb, &key, true, false).await?;
    sync(&fa, &key, true, true).await?;
    assert!(src.join("目标/新名/空/二级").is_dir());
    assert!(!src.join("资料").exists());
    assert_eq!(fs::read(src.join("目标/新名/file"))?, b"remote");
    let before = versions()?;
    let events = BTreeMap::from([
        ("目标/新名".into(), before["目标/新名"].clone()),
        ("批量".into(), before["批量"].clone()),
    ]);
    let pending = fb.observe_view_deletes(&view, &events)?;
    assert_eq!(pending.len(), 6);
    fs::write(src.join("目标/新名/新增"), "late")?;
    sync(&fa, &key, true, true).await?;
    sync(&fb, &key, true, false).await?;
    assert!(
        fb.resolve_view_deletes(&view, &pending, true)
            .await
            .is_err()
    );
    assert!(snapshots::list(&dst, true, None)?.items.is_empty());
    assert!(versions()?.contains_key("批量/空"));
    let left = fb.observe_view_deletes(&view, &BTreeMap::new())?;
    assert!(left.keys().all(|p| p.starts_with("批量")));
    if !left.is_empty() {
        fb.resolve_view_deletes(&view, &left, false).await?;
    }
    assert!(
        fb.move_view_directory("目标/新名", "错误", &before["目标/新名"])
            .await
            .is_err()
    );
    let mut events = events;
    events.insert("目标/新名".into(), versions()?["目标/新名"].clone());
    let pending = fb.observe_view_deletes(&view, &events)?;
    assert_eq!(pending.len(), 7);
    fb.set_backup_deleted(false)?;
    fb.resolve_view_deletes(&view, &pending, true).await?;
    sync(&fb, &key, false, false).await?;
    sync(&fa, &key, true, true).await?;
    assert!(!src.join("目标/新名").exists());
    assert!(!src.join("批量").exists());
    assert!(src.join("目标/保留").is_dir());
    let trash = snapshots::list(&dst, true, None)?.items;
    assert_eq!(trash.len(), 2);
    for item in trash {
        let name = snapshots::recover(&dst, item.id)?;
        let restored = dst.join(&name);
        if item.files == 0 {
            assert!(restored.join("批量/空").is_dir());
        } else {
            assert_eq!(fs::read(restored.join("目标/新名/新增"))?, b"late");
            assert_eq!(fs::read(restored.join("目标/新名/file"))?, b"remote");
            assert!(restored.join("目标/新名/空/二级").is_dir());
        }
        sync(&fb, &key, true, false).await?;
        sync(&fa, &key, true, true).await?;
        assert!(src.join(name).join(item.first_path).is_dir());
    }
    assert_eq!(blocks::verify(&dst)?.damaged, 0);
    Ok(())
}

#[tokio::test]
async fn batch_directory_move_all_or_none_and_layout_roundtrip() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let work = temp.path().join("repo");
    for name in ["a", "b", "existing"] {
        fs::create_dir_all(work.join(name).join("empty/inner"))?;
        fs::write(work.join(name).join("file"), name)?;
    }
    let device = Receiver::open_device(&temp.path().join("device"))?;
    let repo = FolderReplica::open(&device, &work)?;
    repo.initialize_files()?;
    repo.create_repository().await?;
    repo.rebuild_storage(StorageKind::Blocks)?;
    let before = repo.cloud_index()?.unwrap().directory_versions;
    for second in [
        "EXISTING",
        "new-a",
        "new-a/child",
        "a",
        "existing/file/child",
    ] {
        assert!(
            repo.move_view_directories(&[
                ("a", "new-a", &before["a"]),
                ("b", second, &before["b"])
            ])
            .await
            .is_err()
        );
        assert_eq!(repo.cloud_index()?.unwrap().directory_versions, before);
    }
    repo.move_view_directories(&[("a", "new-a", &before["a"]), ("b", "new-b", &before["b"])])
        .await?;
    let versions = repo.cloud_index()?.unwrap().directory_versions;
    repo.move_view_directory("new-b", "b", &versions["new-b"])
        .await?;
    repo.rebuild_storage(StorageKind::Files)?;
    for name in ["new-a", "b", "existing"] {
        assert!(work.join(name).join("empty/inner").is_dir());
        assert_eq!(
            fs::read_to_string(work.join(name).join("file"))?,
            name.trim_start_matches("new-")
        );
    }
    assert!(!work.join("a").exists());
    Ok(())
}
