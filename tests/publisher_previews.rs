use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

use image::{Rgb, RgbImage};
use rustsync::Receiver;
use tempfile::tempdir;

fn bind() -> std::net::SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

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

fn image(path: &Path, color: Rgb<u8>) {
    RgbImage::from_pixel(64, 32, color).save(path).unwrap();
}

#[tokio::test]
async fn publisher_scan_reclaims_old_thumbnails() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let photo = shared.join("photo.png");
    image(&photo, Rgb([1, 2, 3]));
    let device = Receiver::open(&state).unwrap();
    let allowed = [Receiver::open(&root.path().join("receiver"))
        .unwrap()
        .device_id()
        .unwrap()];
    let previews = state.join("previews");

    let first = device.start_share(&shared, bind(), &allowed).await.unwrap();
    first.stop().await.unwrap();
    let before = files(&previews);
    assert_eq!(before.len(), 1);
    let stale = previews.join(&before[0]);
    age(&stale);

    image(&photo, Rgb([9, 9, 9]));
    let second = device.start_share(&shared, bind(), &allowed).await.unwrap();
    let after = files(&previews);
    assert_eq!(after.len(), 1);
    assert!(!after.contains(&before[0]), "旧缩略图应被回收");
    second.stop().await.unwrap();
}

#[tokio::test]
async fn publisher_keeps_thumbnails_referenced_by_local_index() {
    let root = tempdir().unwrap();
    let device_state = root.path().join("device");
    let source_state = root.path().join("source");
    let source_shared = root.path().join("source-shared");
    fs::create_dir(&source_shared).unwrap();
    image(&source_shared.join("a.png"), Rgb([10, 20, 30]));

    let device = Receiver::open(&device_state).unwrap();
    let source = Receiver::open(&source_state).unwrap();
    let allowed = [device.device_id().unwrap()];
    let source_active = source
        .start_share(&source_shared, bind(), &allowed)
        .await
        .unwrap();
    device.sync(&source_active.info().pairing).await.unwrap();
    let previews = device_state.join("previews");
    let indexed = files(&previews);
    assert_eq!(indexed.len(), 1, "同步后应缓存接收端缩略图");

    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    image(&shared.join("b.png"), Rgb([200, 100, 50]));
    let other = Receiver::open(&root.path().join("other"))
        .unwrap()
        .device_id()
        .unwrap();
    let publishing = device
        .start_share(&shared, bind(), std::slice::from_ref(&other))
        .await
        .unwrap();
    let after = files(&previews);
    assert_eq!(after.len(), 2);
    assert!(
        after.contains(&indexed[0]),
        "本地索引引用的缩略图不能被发布端扫描删掉"
    );

    let stale = previews.join(format!("{}.jpg", "b".repeat(64)));
    fs::write(&stale, b"stale").unwrap();
    age(&stale);
    publishing.stop().await.unwrap();
    let again = device.start_share(&shared, bind(), &[other]).await.unwrap();
    assert!(!stale.exists(), "闲置缩略图应被回收");
    assert!(after.contains(&indexed[0]));
    again.stop().await.unwrap();
    source_active.stop().await.unwrap();
}
