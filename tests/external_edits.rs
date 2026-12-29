use anyhow::Result;
use rustsync::{Availability, FolderReplica, Receiver, ShareCodeKind, SyncMode, blocks};
use std::{fs, path::Path};

fn device(root: &Path, id: &str) -> Result<(Receiver, FolderReplica)> {
    let receiver = Receiver::open_device(&root.join(id))?;
    let path = root.join(format!("{id}-files"));
    fs::create_dir_all(&path)?;
    let folder = FolderReplica::open(&receiver, &path)?;
    if folder.repository_pairing()?.is_none() {
        folder.initialize_files()?;
    }
    Ok((receiver, folder))
}

async fn sync(f: &FolderReplica, key: &str) -> Result<()> {
    Box::pin(f.sync(key, true, false)).await?;
    Ok(())
}

fn history(folder: &FolderReplica, path: &str, expected: &[&str]) -> Result<()> {
    let page = blocks::file_history_page(&folder.directory, path, None)?;
    let actual = page
        .versions
        .iter()
        .map(|v| v.hash.clone())
        .collect::<Vec<_>>();
    let wanted = expected
        .iter()
        .map(|v| blake3::hash(v.as_bytes()).to_string())
        .collect::<Vec<_>>();
    assert_eq!(actual, wanted, "{:?}/{path}", folder.directory);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_rename_to_online_destination_keeps_the_last_copy() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, fa) = device(tmp.path(), "a")?;
    let (b, fb) = device(tmp.path(), "b")?;
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    fs::write(fa.directory.join("old"), "only copy")?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    sync(&fb, &fa.share_code(ShareCodeKind::Permanent).await?).await?;
    let _sb = fb.serve();
    sync(&fa, &key).await?;
    fa.set_sync_mode(SyncMode::Selective)?;
    fa.set_policy("new", Availability::Online)?;
    fb.rename("old", "new").await?;
    // The rename is published, but the publisher loses its copy before A syncs.
    fs::remove_file(fb.directory.join("new"))?;
    for force in [false, true] {
        let failure = Box::pin(fa.sync(&key, false, force)).await.err().unwrap();
        assert!(format!("{failure:#}").contains("自动释放失败"));
        assert!(!fa.directory.join("old").exists());
        assert_eq!(fs::read(fa.directory.join("new"))?, b"only copy");
    }
    fb.download("new").await?;
    assert_eq!(fs::read(fb.directory.join("new"))?, b"only copy");
    Box::pin(fa.sync(&key, false, true)).await?;
    assert!(!fa.directory.join("new").exists());
    Ok(())
}

// A deleted working file can only be rehydrated from another device.
async fn keep_replica(root: &Path, a: &Receiver, f: &FolderReplica) -> Result<impl Sized> {
    let (b, other) = device(root, "replica")?;
    let addr = "127.0.0.1:0".parse()?;
    let an = a.start_peer(addr).await?;
    let bn = b.start_peer(addr).await?;
    let sa = f.serve();
    sync(&other, &f.share_code(ShareCodeKind::Temporary).await?).await?;
    let sb = other.serve();
    Ok((an, bn, sa, sb, b, other))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_sync_external_changes_and_history_on_both_peers() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, fa) = device(tmp.path(), "a")?;
    let (b, fb) = device(tmp.path(), "b")?;
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    let root = &fa.directory;
    fs::create_dir_all(root.join("old/sub/empty"))?;
    fs::create_dir(root.join("blank"))?;
    fs::write(root.join("old/sub/doc"), "v1")?;
    fs::write(root.join("same"), "unrelated")?;
    fs::write(root.join("remove"), "deleted")?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    sync(&fb, &fa.share_code(ShareCodeKind::Permanent).await?).await?;
    let _sb = fb.serve();
    for path in ["old/sub/doc", "same"] {
        fs::write(root.join(path), "v2")?;
    }
    sync(&fa, &key).await?;
    sync(&fb, &key).await?;
    let other = &fb.directory;
    fs::remove_file(other.join("remove"))?;
    fs::rename(other.join("old"), other.join("new"))?;
    fs::rename(other.join("blank"), other.join("empty"))?;
    fs::rename(other.join("same"), other.join("renamed"))?;
    fs::write(other.join("atomic.tmp"), "v3")?;
    fs::rename(other.join("atomic.tmp"), other.join("new/sub/doc"))?;
    sync(&fb, &key).await?;
    sync(&fa, &key).await?;
    for f in [&fa, &fb] {
        let dir = &f.directory;
        for p in ["old", "blank", "same"] {
            assert!(!dir.join(p).exists(), "{dir:?}/{p}");
        }
        assert!(dir.join("empty").is_dir() && dir.join("new/sub/empty").is_dir());
        assert_eq!(fs::read(dir.join("new/sub/doc"))?, b"v3");
        assert_eq!(fs::read(dir.join("renamed"))?, b"v2");
        assert_eq!(f.index()?.unwrap().files.len(), 2);
        history(f, "new/sub/doc", &["v2", "v1"])?;
        history(f, "renamed", &["unrelated"])?;
        assert!(!dir.join("remove").exists());
    }
    fs::write(root.join("renamed"), "v4")?;
    fs::remove_dir(root.join("empty"))?;
    sync(&fa, &key).await?;
    sync(&fb, &key).await?;
    for f in [&fa, &fb] {
        history(f, "renamed", &["v2", "unrelated"])?;
        assert!(!f.directory.join("empty").exists());
        assert_eq!(blocks::verify(&f.directory)?.damaged, 0);
    }
    fa.set_sync_mode(SyncMode::Selective)?;
    fb.set_sync_mode(SyncMode::Selective)?;
    // A delete racing with an edit of the same version must not discard the edit.
    fs::remove_file(root.join("renamed"))?;
    fs::write(other.join("renamed"), "concurrent")?;
    sync(&fa, &key).await?;
    sync(&fb, &key).await?;
    sync(&fa, &key).await?;
    assert!(!root.join("renamed").exists());
    assert_eq!(fs::read(other.join("renamed"))?, b"concurrent");
    fa.download_for_user("renamed", true).await?;
    assert_eq!(fs::read(root.join("renamed"))?, b"concurrent");
    // Releasing a resident file must never be treated as an external delete.
    let db = rusqlite::Connection::open(other.join(".RustSync/index.sqlite3"))?;
    db.execute_batch(
        "CREATE TRIGGER fail_release BEFORE INSERT ON released_files
        BEGIN SELECT RAISE(ABORT,'release interrupted'); END;",
    )?;
    assert!(
        format!("{:#}", fb.release("renamed").await.unwrap_err()).contains("release interrupted")
    );
    assert!(!other.join("renamed").exists());
    db.execute_batch("DROP TRIGGER fail_release")?;
    sync(&fb, &key).await?;
    assert_eq!(fs::read(other.join("renamed"))?, b"concurrent");
    fb.release("renamed").await?;
    sync(&fb, &key).await?;
    sync(&fa, &key).await?;
    assert!(!other.join("renamed").exists());
    assert_eq!(fs::read(root.join("renamed"))?, b"concurrent");
    Ok(())
}

#[tokio::test]
async fn case_only_renames_and_atomic_saves_preserve_history() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (_a, f) = device(tmp.path(), "a")?;
    let dir = &f.directory;
    fs::create_dir(dir.join("Docs"))?;
    fs::write(dir.join("Docs/Note"), "before")?;
    let key = f.create_repository().await?;
    fs::write(dir.join("temp"), "editor")?;
    fs::rename(dir.join("temp"), dir.join("Docs/Note"))?;
    sync(&f, &key).await?;
    fs::rename(dir.join("Docs"), dir.join("docs"))?;
    fs::rename(dir.join("docs/Note"), dir.join("docs/NOTE"))?;
    sync(&f, &key).await?;
    let index = f.index()?.unwrap();
    assert_eq!(index.files.len(), 1);
    assert_eq!(index.files[0].path, "docs/NOTE");
    assert_eq!(index.directories, ["docs"]);
    history(&f, "docs/NOTE", &["before"])?;
    assert_eq!(fs::read(dir.join("docs/NOTE"))?, b"editor");
    Ok(())
}

#[tokio::test]
async fn interrupted_history_move_recovers_without_splitting_the_file_family() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, f) = device(tmp.path(), "a")?;
    let dir = f.directory.clone();
    fs::write(dir.join("file"), "one")?;
    let key = f.create_repository().await?;
    fs::write(dir.join("file"), "two")?;
    sync(&f, &key).await?;
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3"))?;
    db.execute_batch(
        "CREATE TRIGGER stop_move BEFORE UPDATE OF path ON versions
        BEGIN SELECT RAISE(ABORT,'stop move'); END;",
    )?;
    fs::rename(dir.join("file"), dir.join("renamed"))?;
    fs::write(dir.join("renamed"), "three")?;
    assert!(format!("{:#}", sync(&f, &key).await.unwrap_err()).contains("stop move"));
    db.execute_batch("DROP TRIGGER stop_move")?;
    drop((a, f, db));
    let (_a, f) = device(tmp.path(), "a")?;
    sync(&f, &key).await?;
    history(&f, "renamed", &["two", "one"])?;
    assert!(!dir.join("file").exists());
    Ok(())
}

#[tokio::test]
async fn missing_files_without_a_trusted_baseline_are_restored() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (_a, f) = device(tmp.path(), "a")?;
    let dir = &f.directory;
    fs::write(dir.join("legacy"), "safe")?;
    let key = f.create_repository().await?;
    let _peer = keep_replica(tmp.path(), &_a, &f).await?;
    let db = rusqlite::Connection::open(dir.join(".RustSync/index.sqlite3"))?;
    db.execute("DELETE FROM working_copy", [])?;
    fs::remove_file(dir.join("legacy"))?;
    sync(&f, &key).await?;
    assert_eq!(fs::read(dir.join("legacy"))?, b"safe");
    db.execute(
        "UPDATE working_copy SET payload=json_set(payload,'$.root','different volume')",
        [],
    )?;
    fs::remove_file(dir.join("legacy"))?;
    sync(&f, &key).await?;
    assert_eq!(fs::read(dir.join("legacy"))?, b"safe");
    Ok(())
}

#[tokio::test]
async fn restart_offline_rename_and_edit_then_reuse_the_old_name() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, f) = device(tmp.path(), "a")?;
    let dir = f.directory.clone();
    fs::write(dir.join("old"), "before")?;
    let key = f.create_repository().await?;
    fs::write(dir.join("old"), "edited")?;
    sync(&f, &key).await?;
    f.pin_paths(vec!["old".to_string()])?;
    drop((a, f));
    fs::rename(dir.join("old"), dir.join("new"))?;
    fs::write(dir.join("new"), "after")?;
    let (_a, f) = device(tmp.path(), "a")?;
    sync(&f, &key).await?;
    assert!(f.index()?.unwrap().files[0].pinned);
    fs::write(dir.join("old"), "edited")?;
    sync(&f, &key).await?;
    history(&f, "old", &[])?;
    history(&f, "new", &["edited", "before"])?;
    fs::remove_file(dir.join("new"))?;
    sync(&f, &key).await?;
    fs::write(dir.join("new"), "after")?;
    sync(&f, &key).await?;
    history(&f, "new", &[])?;
    Ok(())
}

#[tokio::test]
async fn selective_and_online_only_missing_files_cannot_delete_remote_data() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (_a, f) = device(tmp.path(), "a")?;
    let nested = f.directory.join("资料/sub/deep");
    fs::create_dir_all(nested.parent().unwrap())?;
    fs::write(&nested, "also safe")?;
    let path = f.directory.join("local");
    fs::write(&path, "safe")?;
    let key = f.create_repository().await?;
    let _peer = keep_replica(tmp.path(), &_a, &f).await?;
    f.set_sync_mode(SyncMode::Selective)?;
    fs::remove_file(&path)?;
    fs::remove_file(&nested)?;
    sync(&f, &key).await?;
    assert_eq!(f.index()?.unwrap().files.len(), 2);
    f.set_sync_mode(SyncMode::Full)?;
    sync(&f, &key).await?;
    assert_eq!(fs::read(&path)?, b"safe");
    assert_eq!(fs::read(nested)?, b"also safe");
    f.download_for_user("local", true).await?;
    assert_eq!(fs::read(&path)?, b"safe");
    f.set_sync_mode(SyncMode::Selective)?;
    f.set_policy("local", Availability::Online)?;
    fs::remove_file(&path)?;
    sync(&f, &key).await?;
    assert_eq!(f.index()?.unwrap().files.len(), 2);
    Ok(())
}

#[tokio::test]
async fn idle_refresh_does_not_undo_a_rename_waiting_for_a_watcher_tick() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (_a, f) = device(tmp.path(), "a")?;
    let dir = &f.directory;
    fs::create_dir_all(dir.join("old/empty"))?;
    fs::write(dir.join("old/file"), "before")?;
    let key = f.create_repository().await?;
    fs::rename(dir.join("old"), dir.join("new"))?;
    Box::pin(f.sync_with_local_scan(&key, true, false, false)).await?;
    assert!(!dir.join("old").exists());
    sync(&f, &key).await?;
    assert_eq!(f.index()?.unwrap().files[0].path, "new/file");
    assert!(!dir.join("old").exists());
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn unreadable_move_target_cannot_publish_a_deletion() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = tempfile::tempdir()?;
    let (_a, f) = device(tmp.path(), "a")?;
    let dir = &f.directory;
    fs::write(dir.join("old"), "locked")?;
    let key = f.create_repository().await?;
    fs::rename(dir.join("old"), dir.join("new"))?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(dir.join("new"))?;
    assert!(format!("{:#}", sync(&f, &key).await.unwrap_err()).contains("扫描不完整"));
    assert_eq!(f.cloud_index()?.unwrap().files[0].path, "old");
    assert!(!dir.join("old").exists());
    drop(lock);
    sync(&f, &key).await?;
    assert_eq!(fs::read(dir.join("new"))?, b"locked");
    assert_eq!(f.index()?.unwrap().files[0].path, "new");
    Ok(())
}

#[tokio::test]
async fn legacy_mirror_history_moves_before_capture_and_trash_is_recoverable() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let receiver = Receiver::open_device(&tmp.path().join("node"))?;
    let dir = tmp.path().join("plain");
    fs::create_dir(&dir)?;
    let f = FolderReplica::open(&receiver, &dir)?;
    f.set_storage_options(rustsync::StorageOptions {
        block_store: true,
        history_limit: 3,
        ..Default::default()
    })?;
    fs::write(dir.join("old"), "v1")?;
    let key = f.create_repository().await?;
    fs::rename(dir.join("old"), dir.join("new"))?;
    fs::write(dir.join("new"), "v2")?;
    sync(&f, &key).await?;
    history(&f, "new", &["v1"])?;
    fs::remove_file(dir.join("new"))?;
    sync(&f, &key).await?;
    let trash = rustsync::snapshots::list(&dir, true, None)?;
    assert_eq!(trash.items.len(), 1);
    let dest = rustsync::snapshots::recover(&dir, trash.items[0].id)?;
    assert_eq!(fs::read(dir.join(dest).join("new"))?, b"v2");
    Ok(())
}

#[tokio::test]
async fn replaced_parent_is_not_evidence_of_a_mass_deletion() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (_a, f) = device(tmp.path(), "a")?;
    let parent = f.directory.join("mount");
    fs::create_dir(&parent)?;
    fs::write(parent.join("data"), "safe")?;
    let key = f.create_repository().await?;
    let _peer = keep_replica(tmp.path(), &_a, &f).await?;
    fs::rename(&parent, tmp.path().join("other-volume"))?;
    fs::create_dir(&parent)?;
    sync(&f, &key).await?;
    assert_eq!(fs::read(parent.join("data"))?, b"safe");
    assert_eq!(f.index()?.unwrap().files.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copied_rename_reuses_bytes_without_joining_histories() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, pc) = device(tmp.path(), "pc")?;
    let (b, phone) = device(tmp.path(), "phone")?;
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    fs::write(pc.directory.join("old"), "first")?;
    let key = pc.create_repository().await?;
    let _sa = pc.serve();
    sync(&phone, &pc.share_code(ShareCodeKind::Permanent).await?).await?;
    let _sb = phone.serve();
    fs::write(pc.directory.join("old"), "second")?;
    sync(&pc, &key).await?;
    sync(&phone, &key).await?;
    let before = || {
        (
            a.transfer_status().received_bytes,
            b.transfer_status().received_bytes,
        )
    };
    let baseline = before();
    let root = &phone.directory;
    fs::copy(root.join("old"), root.join("new"))?;
    fs::remove_file(root.join("old"))?;
    sync(&phone, &key).await?;
    sync(&pc, &key).await?;
    // 同内容副本必须能独立改名，且不能继承旧路径的历史。
    fs::copy(root.join("new"), root.join("other"))?;
    sync(&phone, &key).await?;
    sync(&pc, &key).await?;
    fs::rename(root.join("new"), root.join("moved"))?;
    sync(&phone, &key).await?;
    sync(&pc, &key).await?;
    assert_eq!(before(), baseline);
    for f in [&pc, &phone] {
        assert!(!f.directory.join("old").exists());
        assert!(!f.directory.join("new").exists());
        for path in ["moved", "other"] {
            assert_eq!(fs::read(f.directory.join(path))?, b"second");
            history(f, path, &[])?;
        }
        assert_eq!(blocks::verify(&f.directory)?.damaged, 0);
    }
    fs::write(root.join("other"), "independent")?;
    sync(&phone, &key).await?;
    sync(&pc, &key).await?;
    for f in [&pc, &phone] {
        assert_eq!(fs::read(f.directory.join("moved"))?, b"second");
        assert_eq!(fs::read(f.directory.join("other"))?, b"independent");
        history(f, "moved", &[])?;
        history(f, "other", &["second"])?;
        assert_eq!(blocks::verify(&f.directory)?.damaged, 0);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selective_external_rename_keeps_old_version_without_network_fetch() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, pc) = device(tmp.path(), "pc")?;
    let (b, phone) = device(tmp.path(), "phone")?;
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    fs::write(pc.directory.join("old"), "same")?;
    let key = pc.create_repository().await?;
    let _sa = pc.serve();
    sync(&phone, &pc.share_code(ShareCodeKind::Permanent).await?).await?;
    let _sb = phone.serve();
    sync(&pc, &key).await?;
    phone.set_sync_mode(SyncMode::Selective)?;
    let received = || {
        (
            a.transfer_status().received_bytes,
            b.transfer_status().received_bytes,
        )
    };
    let baseline = received();
    fs::rename(phone.directory.join("old"), phone.directory.join("new"))?;
    sync(&phone, &key).await?;
    sync(&pc, &key).await?;
    assert!(!phone.directory.join("old").exists());
    assert_eq!(blocks::verify(&phone.directory)?.damaged, 0);
    assert_eq!(phone.download("old").await?, 0);
    assert_eq!(received(), baseline);
    for f in [&pc, &phone] {
        for path in ["old", "new"] {
            assert_eq!(fs::read(f.directory.join(path))?, b"same");
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explorer_removal_stays_online_until_requested() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, source) = device(tmp.path(), "source")?;
    let (b, local) = device(tmp.path(), "local")?;
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    fs::create_dir_all(source.directory.join("dir"))?;
    for p in ["doc", "same", "dir/child"] {
        fs::write(source.directory.join(p), "original")?;
    }
    let key = source.create_repository().await?;
    let _sa = source.serve();
    sync(&local, &source.share_code(ShareCodeKind::Permanent).await?).await?;
    let _sb = local.serve();
    sync(&source, &key).await?;
    local.set_sync_mode(SyncMode::Selective)?;
    local.pin_paths(vec!["doc".into()])?;
    let path = local.directory.join("doc");
    let before = b.transfer_status().received_bytes;
    fs::remove_file(&path)?;
    fs::remove_dir_all(local.directory.join("dir"))?;
    sync(&local, &key).await?;
    sync(&source, &key).await?;
    for p in ["doc", "dir/child"] {
        assert_eq!(fs::read(source.directory.join(p))?, b"original");
        assert!(!local.directory.join(p).exists());
    }
    assert_eq!(fs::read(local.directory.join("same"))?, b"original");
    fs::write(source.directory.join("doc"), "updated")?;
    sync(&source, &key).await?;
    local.sync(&key, true, true).await?;
    assert_eq!(b.transfer_status().received_bytes, before);
    let (_, reopened) = device(tmp.path(), "local")?;
    sync(&reopened, &key).await?;
    let idx = reopened.index()?.unwrap();
    let doc = idx.files.iter().find(|f| f.path == "doc").unwrap();
    assert!(!doc.local && !doc.pinned && !path.exists());
    assert_eq!(blocks::verify(&reopened.directory)?.damaged, 0);
    reopened.download_for_user("doc", true).await?;
    assert_eq!(fs::read(&path)?, b"updated");
    fs::remove_file(&path)?;
    sync(&reopened, &key).await?;
    assert!(!path.exists());
    fs::write(&path, "updated")?;
    sync(&reopened, &key).await?;
    assert_eq!(fs::read(&path)?, b"updated");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn external_deletion_keeps_parents_and_propagates_at_every_depth() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, fa) = device(tmp.path(), "a")?;
    let (b, fb) = device(tmp.path(), "b")?;
    fa.set_sync_mode(SyncMode::Full)?;
    fb.set_sync_mode(SyncMode::Full)?;
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    let paths = [
        "root.txt",
        "dir/shallow.txt",
        "dir/sub/deep.txt",
        "dir/sub/two/deeper.txt",
    ];
    fs::create_dir_all(fa.directory.join("dir/sub/two"))?;
    for path in paths {
        fs::write(fa.directory.join(path), path)?;
    }
    let key = Box::pin(fa.create_repository()).await?;
    let _sa = fa.serve();
    sync(&fb, &fa.share_code(ShareCodeKind::Temporary).await?).await?;
    let _sb = fb.serve();
    sync(&fa, &key).await?;
    #[cfg(windows)]
    {
        // A pre-upgrade record cannot prove when a nested file disappeared.
        let old = paths[3];
        let db = rusqlite::Connection::open(fa.directory.join(".RustSync/index.sqlite3"))?;
        assert_eq!(
            db.execute(
                "UPDATE working_copy SET payload=json_remove(payload,'$.nested_verified')",
                []
            )?,
            1
        );
        drop(db);
        fs::remove_file(fa.directory.join(old))?;
        sync(&fa, &key).await?;
        sync(&fb, &key).await?;
        for f in [&fa, &fb] {
            assert_eq!(fs::read(f.directory.join(old))?, old.as_bytes());
        }
        sync(&fa, &key).await?;
    }
    for path in paths {
        assert_eq!(fs::read(fb.directory.join(path))?, path.as_bytes());
        fs::remove_file(fa.directory.join(path))?;
    }
    for _ in 0..2 {
        sync(&fa, &key).await?;
        sync(&fb, &key).await?;
    }
    let mut unexpected = Vec::new();
    for (label, folder) in [("a", &fa), ("b", &fb)] {
        assert!(folder.directory.join("dir/sub/two").is_dir());
        let index = folder.index()?.expect("repository index");
        for path in paths {
            if folder.directory.join(path).try_exists()?
                || index.files.iter().any(|f| f.path == path)
            {
                unexpected.push(format!("{label}/{path}"));
            }
        }
    }
    assert!(unexpected.is_empty(), "still present: {unexpected:?}");
    Ok(())
}
