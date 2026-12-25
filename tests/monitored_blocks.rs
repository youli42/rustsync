use anyhow::Result;
use rustsync::{FolderReplica, Receiver, ShareCodeKind, StorageKind, blocks};
use std::fs;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitored_edits_deletes_and_renames_match_forced_reconciliation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let [src, dst] = ["src", "dst"].map(|n| temp.path().join(n));
    for dir in [&src, &dst] {
        fs::create_dir(dir)?;
    }
    let [a, b] = ["a", "b"].map(|n| Receiver::open_device(&temp.path().join(n)).unwrap());
    let bind = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(bind).await?;
    let _bn = b.start_peer(bind).await?;
    let publisher = FolderReplica::open(&a, &src)?;
    let receiver = FolderReplica::open(&b, &dst)?;
    publisher.initialize_files()?;
    receiver.initialize_files()?;
    for file in ["old", "edit", "remove", "stable"] {
        fs::write(src.join(file), file)?;
    }
    let key = publisher.create_repository().await?;
    let _serve = publisher.serve();
    receiver
        .join_repository(&publisher.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    receiver.rebuild_storage(StorageKind::Blocks)?;
    receiver.sync(&key, true, true).await?;
    let db = rusqlite::Connection::open(dst.join(".RustSync/index.sqlite3"))?;
    let pending = || -> Result<i64> {
        Ok(db.query_row("SELECT count(*) FROM apply_queue", [], |r| r.get(0))?)
    };
    assert_eq!(pending()?, 0);
    let idle = receiver
        .sync_with_local_scan(&key, true, false, false)
        .await?;
    assert_eq!((idle.files, idle.downloaded_bytes), (4, 0));
    fs::write(src.join("edit"), b"updated")?;
    fs::rename(src.join("old"), src.join("new"))?;
    publisher.sync(&key, true, true).await?;
    publisher.set_sync_mode(rustsync::SyncMode::Selective)?;
    fs::remove_file(src.join("remove"))?;
    publisher.sync(&key, true, true).await?;
    let changed = receiver
        .sync_with_local_scan(&key, true, false, false)
        .await?;
    assert_eq!(changed.files, 4);
    assert!(!src.join("remove").exists());
    assert!(
        receiver
            .index()?
            .unwrap()
            .files
            .iter()
            .any(|f| f.path == "remove" && f.local)
    );
    // 资源管理器只释放本机副本，显式删除共享文件仍应进入对端增量队列。
    publisher
        .delete_everywhere(
            "remove",
            &[("remove".into(), blake3::hash(b"remove").to_string())].into(),
        )
        .await?;
    let deleted = receiver
        .sync_with_local_scan(&key, true, false, false)
        .await?;
    assert_eq!(deleted.files, 3);
    let heads = || -> Result<Vec<(String, String)>> {
        let versions = rusqlite::Connection::open(dst.join(".RustSync/blocks.sqlite3"))?;
        Ok(versions
            .prepare("SELECT path,hash FROM versions WHERE current=1 ORDER BY path")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let current = heads()?;
    assert_eq!(
        current,
        [
            ("edit".to_owned(), blake3::hash(b"updated").to_string()),
            ("new".to_owned(), blake3::hash(b"old").to_string()),
            ("stable".to_owned(), blake3::hash(b"stable").to_string())
        ]
    );
    receiver.sync(&key, true, true).await?;
    assert_eq!(current, heads()?);
    assert_eq!(pending()?, 0);
    assert_eq!(blocks::verify(&dst)?.damaged, 0);
    Ok(())
}
