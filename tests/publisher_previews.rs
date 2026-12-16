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
    let previews = state.join("share-previews");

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
async fn publishing_and_syncing_keep_both_thumbnail_sets() {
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
    let received = device_state.join("previews");
    let cached = files(&received);
    assert_eq!(cached.len(), 1, "同步后应缓存接收端缩略图");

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
    let published = device_state.join("share-previews");
    assert_eq!(files(&published).len(), 1);
    assert_eq!(files(&received), cached, "发布端扫描不应动接收端缓存");

    // 同一设备再同步一次会触发接收端 GC；发布端缩略图不能被删。
    device.sync(&source_active.info().pairing).await.unwrap();
    assert_eq!(files(&received).len(), 1);
    assert_eq!(files(&published).len(), 1);
    assert!(
        !files(&published).is_empty(),
        "接收端 GC 不能删除发布端缩略图"
    );
    publishing.stop().await.unwrap();
    source_active.stop().await.unwrap();
}

#[tokio::test]
async fn remote_receiver_still_gets_thumbnails_after_local_sync() {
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

    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    image(&shared.join("b.png"), Rgb([200, 100, 50]));
    let viewer_state = root.path().join("viewer");
    image(&shared.join("new.webp"), Rgb([70, 90, 120]));
    let viewer = Receiver::open(&viewer_state).unwrap();
    let publishing = device
        .start_share(&shared, bind(), &[viewer.device_id().unwrap()])
        .await
        .unwrap();

    // 接收端自己的同步会触发 GC；之后远端仍应从发布端拿到缩略图。
    device.sync(&source_active.info().pairing).await.unwrap();
    viewer.sync(&publishing.info().pairing).await.unwrap();
    let preview = viewer.preview("b.png").unwrap();
    assert!(!preview.jpeg.is_empty());
    let webp = viewer.preview("new.webp").unwrap();
    assert_eq!(
        image::guess_format(&webp.jpeg).unwrap(),
        image::ImageFormat::Jpeg
    );
    publishing.stop().await.unwrap();
    source_active.stop().await.unwrap();
}

#[test]
fn additional_image_formats_are_bounded_jpeg_thumbnails() {
    let tmp = tempdir().unwrap();
    for ext in ["webp", "gif", "bmp", "ico", "tiff", "qoi", "ppm"] {
        let file = tmp.path().join(format!("sample.{ext}"));
        if ext == "ico" {
            image::RgbaImage::from_pixel(64, 32, image::Rgba([10, 200, 30, 255]))
                .save(&file)
                .unwrap();
        } else {
            image(&file, Rgb([10, 200, 30]));
        }
        let bytes = rustsync::browser_thumbnail(&file).unwrap_or_else(|| panic!("{ext}"));
        assert!(bytes.len() <= 256 * 1024);
        assert_eq!(
            image::guess_format(&bytes).unwrap(),
            image::ImageFormat::Jpeg
        );
        let jpeg = image::load_from_memory(&bytes).unwrap();
        assert_eq!(jpeg.width(), jpeg.height() * 2);
        fs::write(&file, b"broken").unwrap();
        assert!(rustsync::browser_thumbnail(&file).is_none());
    }
}

#[test]
#[ignore = "uses ffmpeg to synthesize test tones"]
fn compressed_audio_produces_bounded_pcm() {
    let tmp = tempdir().unwrap();
    for ext in ["mp3", "flac", "ogg", "m4a", "aac"] {
        let file = tmp.path().join(format!("tone.{ext}"));
        assert!(
            std::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=16",
                    "-ac",
                    "2"
                ])
                .arg(&file)
                .status()
                .unwrap()
                .success()
        );
        let bytes = rustsync::audio_clip(fs::File::open(file).unwrap(), ext)
            .unwrap_or_else(|e| panic!("{ext}: {e}"));
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(bytes.len(), 44 + 44100 * 4 * 15);
        assert!(bytes[44..].iter().any(|&sample| sample != 0));
    }
}
