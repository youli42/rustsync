use std::fs;

use image::{Rgb, RgbImage};
use rustsync::Receiver;
use tempfile::tempdir;

#[tokio::test]
async fn thumbnail_failures_do_not_block_index_sync() {
    let root = tempdir().unwrap();
    let sender = root.path().join("sender");
    let receiver = root.path().join("receiver");
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    RgbImage::from_pixel(64, 32, Rgb([30, 60, 90]))
        .save(shared.join("photo.png"))
        .unwrap();
    fs::write(shared.join("notes.txt"), b"notes").unwrap();

    let api = Receiver::open(&receiver).unwrap();
    let publisher = Receiver::open(&sender).unwrap();
    let allowed = [api.device_id().unwrap()];
    let share = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();

    // 破坏发布端的缩略图缓存，模拟单张缩略图读不出来。
    let previews = sender.join("share-previews");
    let entries: Vec<_> = fs::read_dir(&previews)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    fs::write(&entries[0], b"not a jpeg").unwrap();

    assert_eq!(api.sync(&share.info().pairing).await.unwrap(), 2);
    let snapshot = api.index().unwrap().unwrap();
    assert_eq!(snapshot.files.len(), 2);
    assert!(
        !snapshot.files.iter().any(|file| file.has_preview),
        "没拿到缩略图时不应再标记为有预览"
    );
    assert!(
        api.preview("photo.png").is_err(),
        "损坏的缩略图不应写入本地缓存"
    );

    // 重启发布端会重新生成缩略图，下一次同步应恢复。
    share.stop().await.unwrap();
    let restarted = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    assert_eq!(api.sync(&restarted.info().pairing).await.unwrap(), 2);
    assert!(!api.preview("photo.png").unwrap().jpeg.is_empty());
    restarted.stop().await.unwrap();
}
