use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

use image::{Rgb, RgbImage};
use rustsync::Receiver;
use tempfile::tempdir;

fn age(path: &Path) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    let old = SystemTime::now() - Duration::from_secs(3600);
    file.set_times(fs::FileTimes::new().set_modified(old))
        .unwrap();
}

fn files(directory: &Path) -> Vec<String> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[tokio::test]
async fn sync_reclaims_bodies_and_previews_the_index_no_longer_uses() {
    let root = tempdir().unwrap();
    let sender = root.path().join("sender");
    let receiver = root.path().join("receiver");
    let shared = root.path().join("shared");
    let cache = receiver.join("cache");
    let previews = receiver.join("previews");
    fs::create_dir(&shared).unwrap();
    let photo = shared.join("photo.png");
    RgbImage::from_pixel(96, 48, Rgb([10, 25, 44]))
        .save(&photo)
        .unwrap();
    fs::write(shared.join("notes.txt"), b"notes payload").unwrap();

    let api = Receiver::open(&receiver).unwrap();
    let publisher = Receiver::open(&sender).unwrap();
    let allowed = [api.device_id().unwrap()];
    let first = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    assert_eq!(api.sync(&first.info().pairing).await.unwrap(), 2);
    let old_body = api.get("photo.png").await.unwrap();
    let notes_body = api.get("notes.txt").await.unwrap();
    assert_eq!(files(&cache).len(), 2);
    assert_eq!(files(&previews).len(), 1);
    let old_preview = previews.join(files(&previews)[0].clone());

    first.stop().await.unwrap();
    RgbImage::from_pixel(96, 48, Rgb([220, 120, 10]))
        .save(&photo)
        .unwrap();
    let second = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    assert_eq!(api.sync(&second.info().pairing).await.unwrap(), 2);
    let new_body = api.get("photo.png").await.unwrap();
    assert_ne!(old_body, new_body);

    // 宽限期内不回收，避免和正在进行的读取抢文件。
    let orphan = cache.join("a".repeat(64));
    fs::write(&orphan, b"orphan body").unwrap();
    assert_eq!(api.sync(&second.info().pairing).await.unwrap(), 2);
    assert!(orphan.exists());
    assert!(old_body.exists());

    age(&orphan);
    age(&old_body);
    age(&old_preview);
    assert_eq!(api.sync(&second.info().pairing).await.unwrap(), 2);
    assert!(!orphan.exists(), "闲置的孤儿正文应被回收");
    assert!(!old_body.exists(), "旧版本正文应被回收");
    assert!(!old_preview.exists(), "旧缩略图应被回收");
    assert!(new_body.exists());
    assert!(notes_body.exists());
    assert_eq!(files(&cache).len(), 2);
    assert_eq!(files(&previews).len(), 1);

    // release 仍然只删正文，缩略图继续为索引服务。
    assert_eq!(
        api.release("notes.txt").unwrap(),
        b"notes payload".len() as u64
    );
    assert!(!notes_body.exists());
    assert_eq!(files(&previews).len(), 1);
    second.stop().await.unwrap();
}
