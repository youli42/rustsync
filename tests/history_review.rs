use rustsync::{FolderReplica, Receiver, StorageKind, blocks};
use std::fs;

#[tokio::test]
async fn review_reads_both_layouts_and_never_restores_during_export() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("repo");
    fs::create_dir(&work)?;
    let dev = Receiver::open_device(&tmp.path().join("dev"))?;
    let folder = FolderReplica::open(&dev, &work)?;
    folder.initialize_files()?;
    let name = "配置.txt";
    let path = work.join(name);
    fs::write(&path, "第一版")?;
    let key = folder.create_repository().await?;
    // Migrate a cached pre-upgrade revision after its working copy was edited.
    let cache = work.join(".RustSync/cache");
    fs::create_dir_all(&cache)?;
    fs::write(
        cache.join(blake3::hash("第一版".as_bytes()).to_string()),
        "第一版",
    )?;
    fs::write(&path, "second")?;
    folder.sync(&key, true, true).await?;
    let list = blocks::timeline(&work, name, None)?;
    assert_eq!(list.len(), 2);
    let (head, old) = (list[0].id, list[1].id);
    fs::write(&path, "unsynced")?;
    assert_eq!(
        blocks::document(&work, name, head, true)?.text.unwrap(),
        "unsynced"
    );
    // Never present uncommitted changes as the last signed revision.
    assert!(blocks::document(&work, name, head, false).is_err());
    assert_eq!(
        blocks::document(&work, name, old, false)?.text.unwrap(),
        "第一版"
    );
    assert!(blocks::document(&work, name, old, true).is_err());
    assert!(blocks::document(&work, "another", old, false).is_err());
    assert!(blocks::export_version(&work, name, old, &work).is_err());
    assert!(folder.restore_version_at(old, name, Some(head)).is_err());
    assert_eq!(fs::read(&path)?, b"unsynced");
    fs::write(&path, "second")?;
    folder.rebuild_storage(StorageKind::Blocks)?;
    assert!(!path.exists());
    let body = blocks::document(&work, name, head, true)?;
    assert!(!body.working);
    assert_eq!(body.text.unwrap(), "second");
    assert_eq!(
        blocks::document(&work, name, old, false)?.text.unwrap(),
        "第一版"
    );
    let out = tmp.path().join("out");
    fs::create_dir(&out)?;
    let file = blocks::export_version(&work, name, old, &out)?;
    assert!(blocks::export_version(&work, name, head, &out).is_err());
    assert_eq!(fs::read_to_string(&file)?, "第一版");
    assert!(!path.exists());
    assert!(folder.restore_version_at(old, name, Some(old)).is_err());
    Ok(())
}

#[tokio::test]
async fn deleted_lineage_binary_and_damaged_history() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("repo");
    fs::create_dir(&work)?;
    let dev = Receiver::open_device(&tmp.path().join("dev"))?;
    let folder = FolderReplica::open(&dev, &work)?;
    folder.initialize_files()?;
    let path = work.join("data");
    fs::write(&path, b"\0bin")?;
    let key = folder.create_repository().await?;
    let old = blocks::timeline(&work, "data", None)?[0].id;
    folder
        .delete_everywhere(
            "data",
            &[("data".into(), blake3::hash(b"\0bin").to_string())].into(),
        )
        .await?;
    fs::write(&path, "new")?;
    folder.sync(&key, true, true).await?;
    let rows = blocks::timeline(&work, "data", Some(old))?;
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].current);
    assert!(
        blocks::document(&work, "data", old, false)?
            .reason
            .is_some()
    );
    let archive = fs::read_dir(work.join(".RustSync/history").join(old.to_string()))?
        .next()
        .unwrap()?
        .path();
    fs::write(archive, "bad!")?;
    assert!(blocks::document(&work, "data", old, false).is_err());
    assert!(blocks::export_version(&work, "data", old, tmp.path()).is_err());
    assert!(!tmp.path().join("data").exists());
    Ok(())
}
