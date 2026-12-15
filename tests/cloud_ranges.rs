use rustsync::{FolderReplica, Receiver, ShareCodeKind, StorageOptions, SyncMode};
use std::{fs, time::Duration};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verified_windows_survive_interrupt_restart_and_corruption() -> anyhow::Result<()> {
    const UNIT: usize = 65536;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let a = Receiver::open_device(&root.join("a"))?;
    let b = Receiver::open_device(&root.join("b"))?;
    let addr = "127.0.0.1:0".parse()?;
    let _a = a.start_peer(addr).await?;
    let _b = b.start_peer(addr).await?;
    let work = root.join("reader");
    let source = root.join("source");
    fs::create_dir(&source)?;
    fs::create_dir(&work)?;
    let mut data = vec![0; 128 * UNIT + 79];
    blake3::Hasher::new().finalize_xof().fill(&mut data);
    let hash = blake3::hash(&data).to_string();
    fs::write(source.join("video"), &data)?;
    let fa = FolderReplica::open(&a, &source)?;
    fa.set_storage_options(StorageOptions {
        block_store: true,
        ..Default::default()
    })?;
    fa.create_repository().await?;
    let _serve = fa.serve();
    let fb = FolderReplica::open(&b, &work)?;
    fb.set_sync_mode(SyncMode::Selective)?;
    fb.join_repository(&fa.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    let source_db = rusqlite::Connection::open(source.join(".RustSync/blocks.sqlite3"))?;
    assert_eq!(
        source_db.query_row("SELECT count(*) FROM range_index", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    let received = || b.transfer_status().received_bytes;
    let start = received();
    let pos = 6 * UNIT - 13;
    let slice = fb
        .cloud_range("video", &hash, pos as u64, 4096)
        .await?
        .unwrap();
    assert_eq!(slice, data[pos..pos + 4096]);
    assert_eq!(received() - start, (2 * UNIT) as u64);
    let cache = work.join(".RustSync/read-ranges.sqlite3");
    let db = rusqlite::Connection::open(&cache)?;
    // A store created before range indexes existed must upgrade in place.
    source_db.execute("DELETE FROM range_index", [])?;
    db.execute("UPDATE slices SET data=zeroblob(65536) WHERE idx=5", [])?;
    assert_eq!(
        fb.cloud_range("video", &hash, pos as u64, 4096)
            .await?
            .unwrap(),
        slice
    );
    assert_eq!(received() - start, (3 * UNIT) as u64);
    assert_eq!(
        source_db.query_row("SELECT count(*) FROM range_index", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    let before = received();
    let expected = hash.clone();
    let job = tokio::spawn(async move { fb.cloud_range("video", &expected, 0, 128 * UNIT).await });
    tokio::time::timeout(Duration::from_secs(30), async {
        while received() == before && !job.is_finished() {
            tokio::time::sleep(Duration::from_millis(1)).await
        }
    })
    .await?;
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
    let stored = db.query_row("SELECT count(*) FROM slices", [], |r| r.get::<_, i64>(0))?;
    assert!((3..128).contains(&stored));
    let resumed = FolderReplica::open(&b, &work)?;
    let before = received();
    assert!(
        resumed
            .cloud_range("video", &hash, 0, 128 * UNIT)
            .await?
            .unwrap()
            == data[..128 * UNIT]
    );
    assert_eq!(received() - before, (128 - stored) as u64 * UNIT as u64);
    eprintln!(
        "resume kept {stored} blocks and transferred {} bytes",
        received() - before
    );
    let last = resumed
        .cloud_range("video", &hash, (128 * UNIT) as u64, 79)
        .await?
        .unwrap();
    assert_eq!(last, data[128 * UNIT..]);
    assert_eq!(
        received() - before,
        (128 - stored) as u64 * UNIT as u64 + 79
    );
    assert!(
        resumed
            .cloud_range("video", &hash, u64::MAX, 1)
            .await
            .is_err()
    );
    assert!(resumed.cloud_range("video", &hash, 0, 0).await.is_err());
    assert!(resumed.cloud_range("video", "wrong", 0, 1).await.is_err());
    drop(_serve);
    let before = received();
    assert_eq!(
        resumed
            .cloud_range("video", &hash, pos as u64, 4096)
            .await?
            .unwrap(),
        slice
    );
    assert_eq!(received(), before);
    resumed.clear_cloud_range(&hash)?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM slices", [], |r| r.get::<_, i64>(0))?,
        0
    );
    resumed.clear_range_cache()?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM plans", [], |r| r.get::<_, i64>(0))?,
        0
    );
    assert!(!work.join("video").exists());
    Ok(())
}
