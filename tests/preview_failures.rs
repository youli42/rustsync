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
    RgbImage::from_pixel(64, 32, Rgb([90, 60, 30]))
        .save(shared.join("other.png"))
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
    assert_eq!(entries.len(), 2);
    // 先拿到哈希与文件名的对应关系，再让新的接收端走同一个缩略图批次。
    api.sync(&share.info().pairing).await.unwrap();
    let cached = api.preview("photo.png").unwrap().path;
    fs::write(previews.join(cached.file_name().unwrap()), b"not a jpeg").unwrap();
    fs::remove_dir_all(receiver.join("previews")).unwrap();

    assert_eq!(api.sync(&share.info().pairing).await.unwrap(), 3);
    let snapshot = api.index().unwrap().unwrap();
    let available: Vec<_> = snapshot
        .files
        .iter()
        .filter(|file| file.has_preview)
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(available, ["other.png"], "同批的正常缩略图仍应可用");
    assert!(!api.preview("other.png").unwrap().jpeg.is_empty());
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
    assert_eq!(api.sync(&restarted.info().pairing).await.unwrap(), 3);
    assert!(!api.preview("photo.png").unwrap().jpeg.is_empty());
    restarted.stop().await.unwrap();
}
