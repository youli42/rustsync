use anyhow::Result;
use rustsync::{FolderReplica, Receiver, ShareCodeKind, StorageKind, SyncMode, snapshots};
use std::{fs, path::Path};

fn open(root: &Path, id: &str) -> Result<(Receiver, FolderReplica)> {
    let receiver = Receiver::open_device(&root.join(id))?;
    let path = root.join(format!("{id}-files"));
    fs::create_dir(&path)?;
    let repo = FolderReplica::open(&receiver, &path)?;
    repo.initialize_files()?;
    Ok((receiver, repo))
}

#[tokio::test]
async fn delete_empty_directory() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (_dev, repo) = open(temp.path(), "local")?;
    fs::create_dir(repo.directory.join("empty"))?;
    let key = repo.create_repository().await?;
    let index = repo.index()?.unwrap();
    assert_eq!(index.directories, ["empty"]);
    repo.delete_everywhere("empty", &Default::default()).await?;
    Box::pin(repo.sync(&key, true, false)).await?;
    assert!(!repo.directory.join("empty").exists());
    assert!(repo.index()?.unwrap().directories.is_empty());
    Ok(())
}

#[tokio::test]
async fn download_reads_plain_and_packed_without_materializing() -> Result<()> {
    use std::io::Read;
    let temp = tempfile::tempdir()?;
    let (_dev, repo) = open(temp.path(), "download")?;
    let path = "相册/photo.bin";
    fs::create_dir(repo.directory.join("相册"))?;
    let bytes = vec![0x85; 512 * 1024];
    fs::write(repo.directory.join(path), &bytes)?;
    repo.create_repository().await?;
    for packed in [false, true] {
        if packed {
            repo.rebuild_storage(StorageKind::Blocks)?;
        }
        let mut data = Vec::new();
        repo.open_download(path)?.read_to_end(&mut data)?;
        assert_eq!(data, bytes);
        assert_eq!(repo.directory.join(path).exists(), !packed);
        assert!(repo.open_download("missing").is_err());
    }
    Ok(())
}

#[tokio::test]
async fn packed_batch_checks_the_confirmation_and_preserves_trash() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (_dev, repo) = open(temp.path(), "local")?;
    let root = &repo.directory;
    fs::create_dir_all(root.join("tree/nested/empty"))?;
    fs::write(root.join("tree/nested/doc"), "contents")?;
    fs::write(root.join("file"), "other")?;
    fs::write(root.join("tree2"), "untouched")?;
    let key = repo.create_repository().await?;
    repo.rebuild_storage(StorageKind::Blocks)?;
    let index = repo.index()?.unwrap();
    let roots = ["tree", "tree/nested/doc", "file"].map(String::from).into();
    let files = index
        .files
        .into_iter()
        .filter(|f| f.path != "tree2")
        .map(|f| (f.path, f.content_hash))
        .collect();
    assert!(repo.delete_selection(&roots, &files, "stale").is_err());
    assert!(
        repo.delete_selection(&roots, &Default::default(), &index.delete_revision)
            .is_err()
    );
    assert!(snapshots::list(root, true, None)?.items.is_empty());
    assert_eq!(repo.index()?.unwrap().files.len(), 3);
    repo.delete_selection(&roots, &files, &index.delete_revision)?;
    Box::pin(repo.sync(&key, true, false)).await?;
    let after = repo.index()?.unwrap();
    assert_eq!(after.files.len(), 1);
    assert_eq!(after.files[0].path, "tree2");
    assert!(after.directories.is_empty());
    let trash = snapshots::list(root, true, None)?;
    assert_eq!(trash.items.len(), 2);
    let folder = trash
        .items
        .iter()
        .find(|t| t.first_path.starts_with("tree"))
        .unwrap();
    let restored = root.join(snapshots::recover(root, folder.id)?);
    assert_eq!(fs::read(restored.join("tree/nested/doc"))?, b"contents");
    assert!(restored.join("tree/nested/empty").is_dir());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_and_online_deletes_reach_peer_and_reject_local_edits() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (a, src) = open(temp.path(), "src")?;
    let (b, dst) = open(temp.path(), "dst")?;
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    let root = &src.directory;
    fs::create_dir_all(root.join("tree/nested/empty"))?;
    fs::create_dir_all(root.join("online"))?;
    for path in [
        "tree/nested/local",
        "tree/online",
        "online/remote",
        "single",
    ] {
        fs::write(root.join(path), path)?;
    }
    let key = src.create_repository().await?;
    let _sa = src.serve();
    dst.set_sync_mode(SyncMode::Selective)?;
    Box::pin(dst.sync(
        &src.share_code(ShareCodeKind::Temporary).await?,
        true,
        false,
    ))
    .await?;
    let _sb = dst.serve();
    dst.download_for_user("tree/nested/local", true).await?;
    let index = dst.index()?.unwrap();
    assert_eq!(index.files.iter().filter(|f| f.local).count(), 1);
    let files = index
        .files
        .into_iter()
        .map(|f| (f.path, f.content_hash))
        .collect();
    let roots = ["tree", "tree/nested", "single", "online"]
        .map(String::from)
        .into();
    let doc = dst.directory.join("tree/nested/local");
    fs::write(&doc, "unsaved")?;
    assert!(
        dst.delete_selection(&roots, &files, &index.delete_revision)
            .is_err()
    );
    assert_eq!(fs::read(&doc)?, b"unsaved");
    assert_eq!(dst.index()?.unwrap().files.len(), 4);
    fs::write(&doc, "tree/nested/local")?;
    dst.delete_selection(&roots, &files, &index.delete_revision)?;
    assert!(!dst.directory.join("tree").exists());
    assert!(!dst.directory.join("online").exists());
    assert!(
        fs::read_dir(dst.directory.join(".RustSync/backup/tree/nested"))?
            .next()
            .is_some()
    );
    Box::pin(src.sync(&key, true, false)).await?;
    assert!(src.index()?.unwrap().files.is_empty());
    assert!(src.index()?.unwrap().directories.is_empty());
    assert!(!src.directory.join("tree").exists());
    Ok(())
}

#[tokio::test]
async fn interrupted_batch_retries_unfinished_cleanup_after_reopening() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (device, repo) = open(temp.path(), "local")?;
    let root = repo.directory.clone();
    fs::create_dir_all(root.join("folder/nested"))?;
    fs::write(root.join("folder/nested/doc"), "safe")?;
    fs::write(root.join("another"), "other")?;
    let key = repo.create_repository().await?;
    let index = repo.index()?.unwrap();
    let files = index
        .files
        .into_iter()
        .map(|f| (f.path, f.content_hash))
        .collect();
    let roots = ["folder", "another"].map(String::from).into();
    let db = rusqlite::Connection::open(root.join(".RustSync/index.sqlite3"))?;
    db.execute_batch(
        "CREATE TRIGGER stop_cleanup BEFORE DELETE ON materialized_files
      WHEN OLD.path='another' BEGIN SELECT RAISE(ABORT,'cleanup failed'); END;",
    )?;
    let error = repo
        .delete_selection(&roots, &files, &index.delete_revision)
        .unwrap_err();
    assert!(format!("{error:#}").contains("cleanup failed"));
    assert!(repo.cloud_index()?.unwrap().files.is_empty());
    assert!(root.join("folder/nested/doc").is_file());
    db.execute_batch("DROP TRIGGER stop_cleanup")?;
    drop((repo, db));
    let reopened = FolderReplica::open(&device, &root)?;
    Box::pin(reopened.sync(&key, true, false)).await?;
    assert!(!root.join("folder").exists());
    assert!(!root.join("another").exists());
    assert!(reopened.index()?.unwrap().files.is_empty());
    assert!(
        fs::read_dir(root.join(".RustSync/backup/folder/nested"))?
            .next()
            .is_some()
    );
    Ok(())
}
