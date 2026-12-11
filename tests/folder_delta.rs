use std::{fs, path::Path};

use rustsync::Receiver;
use tempfile::tempdir;

fn data() -> Vec<u8> {
    let mut value = 0x1234_5678_u32;
    (0..4 * 1024 * 1024)
        .map(|_| {
            value ^= value << 13;
            value ^= value >> 17;
            value ^= value << 5;
            value as u8
        })
        .collect()
}

fn write(path: &Path, data: &[u8]) {
    fs::write(path, data).unwrap();
}

#[tokio::test]
async fn folder_sync_reuses_the_previous_copy_across_refresh_and_restart() {
    let root = tempdir().unwrap();
    let shared = root.path().join("share");
    fs::create_dir_all(shared.join("nested")).unwrap();
    let mut body = data();
    write(&shared.join("nested/large.bin"), &body);
    write(&shared.join("keep.txt"), b"unchanged");
    write(&shared.join("remove.txt"), b"old");

    let state = root.path().join("receiver");
    let receiver = Receiver::open(&state).unwrap();
    let publisher = Receiver::open(&root.path().join("publisher")).unwrap();
    let share = publisher
        .start_share(
            &shared,
            "127.0.0.1:0".parse().unwrap(),
            &[receiver.device_id().unwrap()],
        )
        .await
        .unwrap();
    let pairing = &share.info().pairing;
    let first = receiver.sync_all(pairing, None).await.unwrap();
    assert_eq!(first.files, 3);
    assert_eq!(first.downloaded_bytes, body.len() as u64 + 12);

    // A small insertion shifts all following offsets, so fixed blocks alone cannot pass.
    body.splice(200..200, b"inserted bytes".iter().copied());
    body[2_000_000..2_000_512].fill(0);
    write(&shared.join("nested/large.bin"), &body);
    write(&shared.join("nested/new.txt"), b"new");
    fs::remove_file(shared.join("remove.txt")).unwrap();
    receiver.sync(pairing).await.unwrap();
    drop(receiver);

    let receiver = Receiver::open(&state).unwrap();
    let updated = receiver.sync_all(pairing, None).await.unwrap();
    assert_eq!(updated.files, 3);
    assert!(
        (3..body.len() as u64 / 4).contains(&updated.downloaded_bytes),
        "downloaded {} bytes for a {}-byte file",
        updated.downloaded_bytes,
        body.len()
    );
    let unchanged = receiver.sync_all(pairing, None).await.unwrap();
    assert_eq!(unchanged.downloaded_bytes, 0);
    share.stop().await.unwrap();

    let snapshot = receiver.index().unwrap().unwrap();
    assert_eq!(
        snapshot
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        ["keep.txt", "nested/large.bin", "nested/new.txt"]
    );
    assert!(snapshot.files.iter().all(|file| file.local));
    for (path, content) in [
        ("keep.txt", b"unchanged".as_slice()),
        ("nested/large.bin", &body),
        ("nested/new.txt", b"new"),
    ] {
        assert_eq!(
            fs::read(receiver.get(path).await.unwrap()).unwrap(),
            content
        );
    }
    assert!(receiver.get("remove.txt").await.is_err());
}

#[tokio::test]
async fn folder_sync_falls_back_when_the_basis_is_missing() {
    let root = tempdir().unwrap();
    let shared = root.path().join("share");
    fs::create_dir(&shared).unwrap();
    let mut body = data();
    write(&shared.join("large.bin"), &body);
    let receiver = Receiver::open(&root.path().join("receiver")).unwrap();
    let publisher = Receiver::open(&root.path().join("publisher")).unwrap();
    let share = publisher
        .start_share(
            &shared,
            "127.0.0.1:0".parse().unwrap(),
            &[receiver.device_id().unwrap()],
        )
        .await
        .unwrap();
    let pairing = &share.info().pairing;
    let old = {
        receiver.sync_all(pairing, None).await.unwrap();
        receiver.get("large.bin").await.unwrap()
    };
    body.push(42);
    write(&shared.join("large.bin"), &body);
    receiver.sync(pairing).await.unwrap();
    fs::remove_file(old).unwrap();

    let report = receiver.sync_all(pairing, None).await.unwrap();
    assert_eq!(report.downloaded_bytes, body.len() as u64);
    assert_eq!(
        fs::read(receiver.get("large.bin").await.unwrap()).unwrap(),
        body
    );
    share.stop().await.unwrap();
}
