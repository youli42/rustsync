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
async fn index_refreshes_when_shared_files_change() {
    let root = tempdir().unwrap();
    let sender = root.path().join("sender");
    let receiver = root.path().join("receiver");
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let file = shared.join("note.txt");
    fs::write(&file, b"AAAA").unwrap();
    age(&file);

    let api = Receiver::open(&receiver).unwrap();
    let publisher = Receiver::open(&sender).unwrap();
    let allowed = [api.device_id().unwrap()];
    let share = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    assert_eq!(api.sync(&share.info().pairing).await.unwrap(), 1);
    assert_eq!(api.index().unwrap().unwrap().files[0].size, 4);

    // 同尺寸改内容：索引在下次同步时重新哈希，不需要重启发布端。
    fs::write(&file, b"BBBB").unwrap();
    assert_eq!(api.sync(&share.info().pairing).await.unwrap(), 1);
    assert_eq!(
        fs::read(api.get("note.txt").await.unwrap()).unwrap(),
        b"BBBB"
    );

    // 尺寸变化同样生效。
    fs::write(&file, b"CCCCC").unwrap();
    assert_eq!(api.sync(&share.info().pairing).await.unwrap(), 1);
    assert_eq!(api.index().unwrap().unwrap().files[0].size, 5);
    assert_eq!(
        fs::read(api.get("note.txt").await.unwrap()).unwrap(),
        b"CCCCC"
    );
    share.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn non_utf8_names_are_skipped_instead_of_breaking_publish() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let root = tempdir().unwrap();
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    fs::write(shared.join("ok.txt"), b"ok").unwrap();
    fs::write(shared.join(OsStr::from_bytes(b"bad-\xff.txt")), b"bad").unwrap();

    let publisher = Receiver::open(&root.path().join("publisher")).unwrap();
    let receiver = Receiver::open(&root.path().join("receiver")).unwrap();
    let allowed = [receiver.device_id().unwrap()];
    let share = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    assert_eq!(share.info().files, 1);
    assert_eq!(receiver.sync(&share.info().pairing).await.unwrap(), 1);
    share.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn replaced_file_with_preserved_mtime_is_rehashed() {
    let root = tempdir().unwrap();
    let sender = root.path().join("sender");
    let receiver = root.path().join("receiver");
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let file = shared.join("note.txt");
    fs::write(&file, b"AAAA").unwrap();
    if fs::metadata(&file).unwrap().created().is_err() {
        return;
    }
    age(&file);
    let old_mtime = fs::metadata(&file).unwrap().modified().unwrap();

    let api = Receiver::open(&receiver).unwrap();
    let publisher = Receiver::open(&sender).unwrap();
    let allowed = [api.device_id().unwrap()];
    let share = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    api.sync(&share.info().pairing).await.unwrap();

    // 换一个新文件并把修改时间改回去，模拟保留时间戳的替换。
    fs::remove_file(&file).unwrap();
    fs::write(&file, b"BBBB").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(old_mtime))
        .unwrap();

    api.sync(&share.info().pairing).await.unwrap();
    assert_eq!(
        fs::read(api.get("note.txt").await.unwrap()).unwrap(),
        b"BBBB"
    );
    share.stop().await.unwrap();
}
