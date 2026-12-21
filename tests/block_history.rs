use rustsync::{FolderReplica, Receiver, ShareCodeKind, StorageOptions, blocks};
use std::fs;

#[tokio::test]
async fn dedup_restore_prune_and_detect_corruption() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("share");
    fs::create_dir(&dir).unwrap();
    let device = Receiver::open(&temp.path().join("device")).unwrap();
    let path = dir.join("one");
    let bytes = vec![7u8; 1024 * 1024];
    fs::write(&path, &bytes).unwrap();
    fs::write(dir.join("two"), &bytes).unwrap();
    let share = device.host_folder(&dir).await.unwrap();
    share
        .set_storage_options(StorageOptions {
            block_store: true,
            history_limit: 2,
            ..Default::default()
        })
        .unwrap();
    share.scan_directory(true).await.unwrap();
    let initial = blocks::inspect(&dir).unwrap();
    assert_eq!(initial.logical_bytes, 2 * bytes.len() as i64);
    assert!(initial.stored_bytes <= bytes.len() as i64);
    let id = initial
        .versions
        .iter()
        .find(|v| v.path == "one")
        .unwrap()
        .id;
    assert!(blocks::remove_history(&dir, id).is_err());
    fs::write(&path, "new").unwrap();
    share.scan_directory(true).await.unwrap();
    fs::write(&path, "local edits").unwrap();
    assert!(blocks::restore(&dir, id).is_err());
    share.scan_directory(true).await.unwrap();
    blocks::restore(&dir, id).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    share.scan_directory(true).await.unwrap();
    assert!(
        !blocks::inspect(&dir)
            .unwrap()
            .versions
            .iter()
            .any(|v| v.id == id)
    );
    let old = blocks::inspect(&dir)
        .unwrap()
        .versions
        .into_iter()
        .find(|v| !v.current)
        .unwrap();
    blocks::remove_history(&dir, old.id).unwrap();
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3")).unwrap();
    let mut stmt = db.prepare("SELECT hash FROM blocks").unwrap();
    for hash in stmt.query_map([], |r| r.get::<_, String>(0)).unwrap() {
        let hash = hash.unwrap();
        fs::write(
            dir.join(".RustSync/blocks")
                .join(&hash[..2])
                .join(&hash[2..]),
            [0],
        )
        .unwrap();
    }
    let current = blocks::inspect(&dir)
        .unwrap()
        .versions
        .into_iter()
        .find(|v| v.current)
        .unwrap();
    assert!(blocks::restore(&dir, current.id).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[tokio::test]
async fn history_is_local_and_restore_syncs_as_a_new_edit() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("source");
    let target = temp.path().join("target");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&target).unwrap();
    let a = Receiver::open(&temp.path().join("a")).unwrap();
    let b = Receiver::open(&temp.path().join("b")).unwrap();
    let _node = a.start_peer("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let path = dir.join("doc.txt");
    fs::write(&path, "v1").unwrap();
    let share = a.host_folder(&dir).await.unwrap();
    let fb = FolderReplica::open(&b, &target).unwrap();
    fb.set_storage_options(StorageOptions {
        block_store: true,
        history_limit: 3,
        ..Default::default()
    })
    .unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    fb.sync(&code, true, true).await.unwrap();
    fs::write(&path, "version 2").unwrap();
    fb.sync(&code, true, true).await.unwrap();
    let old = blocks::inspect(&target)
        .unwrap()
        .versions
        .into_iter()
        .find(|v| !v.current)
        .unwrap();
    blocks::restore(&target, old.id).unwrap();
    fb.sync(&code, true, true).await.unwrap();
    assert_eq!(fs::read(path).unwrap(), b"v1");
    assert_eq!(blocks::inspect(&dir).unwrap().blocks, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn combine_sources_and_upload_only_missing_blocks() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("source");
    let bdir = temp.path().join("first");
    let cdir = temp.path().join("second");
    for path in [&dir, &bdir, &cdir] {
        fs::create_dir(path).unwrap();
    }
    let [a, b, c] = ["a", "b", "c"].map(|id| Receiver::open(&temp.path().join(id)).unwrap());
    let bind = "127.0.0.1:0".parse().unwrap();
    let _an = a.start_peer(bind).await.unwrap();
    let _bn = b.start_peer(bind).await.unwrap();
    let _cn = c.start_peer(bind).await.unwrap();
    let mut bytes = vec![0u8; 4 * 1024 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut bytes);
    fs::write(dir.join("data"), &bytes).unwrap();
    let share = a.host_folder(&dir).await.unwrap();
    let options = StorageOptions {
        block_store: true,
        history_limit: 2,
        ..Default::default()
    };
    share.set_storage_options(options).unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let first = FolderReplica::open(&b, &bdir).unwrap();
    let second = FolderReplica::open(&c, &cdir).unwrap();
    first.set_storage_options(options).unwrap();
    second.set_storage_options(options).unwrap();
    first.sync(&code, true, true).await.unwrap();
    // Exercise serving from the block store after the whole-file cache is gone.
    let full_cache = bdir
        .join(".RustSync/cache")
        .join(blake3::hash(&bytes).to_hex().as_str());
    fs::remove_file(&full_cache).unwrap();
    let _registration = first.serve();
    let before = a.transfer_status().sent_bytes;
    let received = second
        .sync(&code, true, true)
        .await
        .unwrap()
        .downloaded_bytes;
    assert_eq!(received, bytes.len() as u64);
    let owner = a.transfer_status().sent_bytes - before;
    let peer = b.transfer_status().sent_bytes;
    assert!(owner > 0 && peer > 0);
    assert_eq!(owner + peer, received);
    assert_eq!(fs::read(cdir.join("data")).unwrap(), bytes);
    bytes[700000] ^= 1;
    fs::write(cdir.join("data"), &bytes).unwrap();
    let before = c.transfer_status().sent_bytes;
    second.sync(&code, true, true).await.unwrap();
    let sent = c.transfer_status().sent_bytes - before;
    assert!(sent > 0 && sent < bytes.len() as u64 / 3, "sent {sent}");
    assert_eq!(fs::read(dir.join("data")).unwrap(), bytes);
    fs::write(dir.join("same"), &bytes).unwrap();
    let report = second.sync(&code, true, true).await.unwrap();
    assert_eq!(report.downloaded_bytes, 0);
    assert_eq!(fs::read(cdir.join("same")).unwrap(), bytes);
}

#[tokio::test]
async fn reopened_chunk_download_skips_only_verified_blocks() {
    use fastcdc::v2020::StreamCDC;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = root.join("src");
    let target = root.join("dst");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let a = Receiver::open(&root.join("a")).unwrap();
    let _node = a.start_peer("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let mut bytes = vec![0u8; 2 * 1024 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut bytes);
    fs::write(source.join("sample"), &bytes).unwrap();
    let share = a.host_folder(&source).await.unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let client =
        || FolderReplica::open(&Receiver::open(&root.join("b")).unwrap(), &target).unwrap();
    let folder = client();
    folder
        .set_storage_options(StorageOptions {
            block_store: true,
            ..Default::default()
        })
        .unwrap();
    folder.set_sync_mode(rustsync::SyncMode::Selective).unwrap();
    folder.sync(&code, true, true).await.unwrap();
    drop(folder);
    let db = rusqlite::Connection::open(target.join(".RustSync/blocks.sqlite3")).unwrap();
    let hash = blake3::hash(&bytes).to_hex().to_string();
    let mut reused = 0;
    for (i, part) in StreamCDC::new(bytes.as_slice(), 16384, 65536, 262144)
        .take(6)
        .enumerate()
    {
        let mut data = part.unwrap().data;
        let block = blake3::hash(&data).to_hex().to_string();
        if i == 1 {
            data[0] ^= 1;
        } else {
            reused += data.len();
        }
        let shard = target.join(".RustSync/blocks").join(&block[..2]);
        fs::create_dir_all(&shard).unwrap();
        fs::write(shard.join(&block[2..]), &data).unwrap();
        db.execute(
            "INSERT INTO incoming(target,hash,size) VALUES(?1,?2,?3)",
            rusqlite::params![hash, block, data.len() as i64],
        )
        .unwrap();
    }
    drop(db);
    let received = client().download("sample").await.unwrap();
    assert_eq!(received as usize, bytes.len() - reused);
    assert_eq!(fs::read(target.join("sample")).unwrap(), bytes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remaining_source_repairs_an_interrupted_parallel_download() {
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let [a, b, c] = ["a", "b", "c"].map(|id| Receiver::open(&root.join(id)).unwrap());
    let bind = "127.0.0.1:0".parse().unwrap();
    let _an = a.start_peer(bind).await.unwrap();
    let bn = b.start_peer(bind).await.unwrap();
    let _cn = c.start_peer(bind).await.unwrap();
    let [src, replica, target] = ["src", "replica", "target"].map(|name| root.join(name));
    for dir in [&src, &replica, &target] {
        fs::create_dir(dir).unwrap();
    }
    let mut bytes = vec![0u8; 12 * 1024 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut bytes);
    fs::write(src.join("stream"), &bytes).unwrap();
    let share = a.host_folder(&src).await.unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let first = FolderReplica::open(&b, &replica).unwrap();
    first.sync(&code, true, false).await.unwrap();
    let _reg = first.serve();
    let second = FolderReplica::open(&c, &target).unwrap();
    second
        .set_storage_options(StorageOptions {
            block_store: true,
            ..Default::default()
        })
        .unwrap();
    second.set_sync_mode(rustsync::SyncMode::Selective).unwrap();
    second.sync(&code, true, false).await.unwrap();
    let job = tokio::spawn(async move { second.download("stream").await });
    tokio::time::timeout(Duration::from_secs(20), async {
        while b.transfer_status().sent_bytes < 256 * 1024 {
            assert!(!job.is_finished(), "second source did not participate");
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    bn.stop().await.unwrap();
    tokio::time::timeout(Duration::from_secs(45), job)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(target.join("stream")).unwrap(), bytes);
    // At most the in-flight batch can be duplicated, never the entire file.
    let received = c.transfer_status().received_bytes;
    assert!(
        received >= bytes.len() as u64 && received <= bytes.len() as u64 + 8 * 262144,
        "received {received}"
    );
}
