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
    db.execute("UPDATE blocks SET data=zeroblob(length(data))", [])
        .unwrap();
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
