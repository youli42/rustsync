use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

use rustsync::Receiver;
use tempfile::tempdir;

fn age(path: &Path) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    let old = SystemTime::now() - Duration::from_secs(3600);
    file.set_times(fs::FileTimes::new().set_modified(old))
        .unwrap();
}

#[tokio::test]
async fn get_recovers_when_the_publisher_copy_changed_after_sync() {
    let root = tempdir().unwrap();
    let sender = root.path().join("sender");
    let receiver = root.path().join("receiver");
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let same_size = shared.join("a.txt");
    let new_size = shared.join("b.txt");
    fs::write(&same_size, b"AAAA").unwrap();
    fs::write(&new_size, b"XXXX").unwrap();
    age(&same_size);
    age(&new_size);

    let api = Receiver::open(&receiver).unwrap();
    let publisher = Receiver::open(&sender).unwrap();
    let allowed = [api.device_id().unwrap()];
    let share = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    assert_eq!(api.sync(&share.info().pairing).await.unwrap(), 2);

    // 同尺寸改内容：下载时哈希不匹配 -> 自动刷新索引 -> 重试。
    fs::write(&same_size, b"BBBB").unwrap();
    assert_eq!(fs::read(api.get("a.txt").await.unwrap()).unwrap(), b"BBBB");

    // 尺寸变化：发布端拒绝旧版本 -> 同样自动刷新并重试。
    fs::write(&new_size, b"YYYYY").unwrap();
    assert_eq!(fs::read(api.get("b.txt").await.unwrap()).unwrap(), b"YYYYY");
    let snapshot = api.index().unwrap().unwrap();
    assert_eq!(snapshot.files.len(), 2);
    // 重试前必须真的刷新过索引，否则拿不到新尺寸。
    assert!(
        snapshot
            .files
            .iter()
            .any(|file| file.path == "b.txt" && file.size == 5),
        "失败后应刷新索引再重试"
    );
    share.stop().await.unwrap();
}

#[tokio::test]
async fn repeated_stale_errors_surface_instead_of_looping() {
    let root = tempdir().unwrap();
    let sender = root.path().join("sender");
    let receiver = root.path().join("receiver");
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let file = shared.join("a.txt");
    fs::write(&file, b"AAAA").unwrap();
    age(&file);

    let api = Receiver::open(&receiver).unwrap();
    let publisher = Receiver::open(&sender).unwrap();
    let allowed = [api.device_id().unwrap()];
    let share = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    api.sync(&share.info().pairing).await.unwrap();

    // 索引里的文件被删掉：重试一次后仍然失败，错误要正常返回。
    fs::remove_file(&file).unwrap();
    assert!(api.get("a.txt").await.is_err());
    share.stop().await.unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn sharing_violation_does_not_refresh_the_index() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = tempdir().unwrap();
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let file = shared.join("locked.txt");
    fs::write(&file, b"data").unwrap();

    let api = Receiver::open(&root.path().join("receiver")).unwrap();
    let publisher = Receiver::open(&root.path().join("sender")).unwrap();
    let share = publisher
        .start_share(
            &shared,
            "127.0.0.1:0".parse().unwrap(),
            &[api.device_id().unwrap()],
        )
        .await
        .unwrap();
    api.sync(&share.info().pairing).await.unwrap();
    fs::write(shared.join("new.txt"), b"new").unwrap();
    let _exclusive = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(file)
        .unwrap();

    let error = api.get("locked.txt").await.unwrap_err();
    assert!(
        error.to_string().contains("publisher: open indexed file"),
        "{error:#}"
    );
    assert_eq!(api.index().unwrap().unwrap().files.len(), 1);
    share.stop().await.unwrap();
}
