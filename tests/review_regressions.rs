use anyhow::{Result, ensure};
use rustsync::{FolderReplica, Receiver, SyncMode};
use std::{fs, path::Path};

fn plain(root: &Path, name: &str) -> Result<(Receiver, FolderReplica)> {
    let device = Receiver::open_device(&root.join(name))?;
    let dir = root.join(format!("{name}-files"));
    fs::create_dir_all(&dir)?;
    let folder = FolderReplica::open(&device, &dir)?;
    folder.initialize_files()?;
    folder.set_sync_mode(SyncMode::Full)?;
    Ok((device, folder))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_plain_history_from_an_async_task() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (device, folder) = plain(tmp.path(), "saved")?;
    let dir = folder.directory.clone();
    fs::write(dir.join("doc"), b"test")?;
    let pairing = Box::pin(folder.create_repository()).await?;
    ensure!(dir.join(".RustSync/blocks.sqlite3").is_file());
    drop(folder);
    let empty = tmp.path().join("empty");
    fs::create_dir(&empty)?;
    let empty = empty.canonicalize()?;
    assert!(
        FolderReplica::restore_async(&device, &dir, Some("wrong"))
            .await
            .is_err()
    );
    for _ in 0..2 {
        let (failed, foreground, background) = tokio::join!(
            FolderReplica::restore_async(&device, &empty, Some(&pairing)),
            FolderReplica::restore_async(&device, &dir, Some(&pairing)),
            FolderReplica::restore_async(&device, &dir, Some(&pairing)),
        );
        assert!(failed.is_err());
        assert!(!empty.join(".RustSync").try_exists()?);
        for opened in [foreground?, background?] {
            assert_eq!(opened.repository_pairing()?.as_ref(), Some(&pairing));
            Box::pin(opened.sync(&pairing, true, false)).await?;
            assert_eq!(fs::read(dir.join("doc"))?, b"test");
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_blocks_and_reject_missing_index() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let device = Receiver::open_device(&tmp.path().join("device"))?;
    let dir = tmp.path().join("blocks");
    fs::create_dir(&dir)?;
    let dir = dir.canonicalize()?;
    let folder = FolderReplica::open_async(&device, &dir).await?;
    let index = dir.join(".RustSync/index.sqlite3");
    assert!(
        FolderReplica::restore_async(&device, &dir, None)
            .await
            .is_err()
    );
    assert!(!index.try_exists()?);
    let folder = tokio::task::spawn_blocking(move || -> Result<_> {
        folder.rebuild_storage(rustsync::StorageKind::Blocks)?;
        Ok(folder)
    })
    .await??;
    fs::write(dir.join("doc"), b"blocks")?;
    let key = Box::pin(folder.create_repository()).await?;
    drop(folder);
    let restored = FolderReplica::restore_async(&device, &dir, Some(&key)).await?;
    assert_eq!(
        restored.storage_kind()?,
        Some(rustsync::StorageKind::Blocks)
    );
    Box::pin(restored.sync(&key, true, false)).await?;
    Ok(())
}
