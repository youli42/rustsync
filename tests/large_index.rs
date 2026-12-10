use std::fs;

use rustsync::Receiver;
use tempfile::tempdir;

#[tokio::test]
async fn large_index_is_transferred_in_batches() {
    let root = tempdir().unwrap();
    let sender = root.path().join("sender");
    let receiver = root.path().join("receiver");
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let count = 2600;
    for index in 0..count {
        fs::write(
            shared.join(format!("f{index:05}.txt")),
            format!("payload {index}"),
        )
        .unwrap();
    }

    let api = Receiver::open(&receiver).unwrap();
    let publisher = Receiver::open(&sender).unwrap();
    let allowed = [api.device_id().unwrap()];
    let share = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    assert_eq!(api.sync(&share.info().pairing).await.unwrap(), count);
    assert_eq!(api.index().unwrap().unwrap().files.len(), count);
    assert_eq!(
        fs::read(api.get("f01234.txt").await.unwrap()).unwrap(),
        b"payload 1234"
    );
    share.stop().await.unwrap();
}

#[tokio::test]
async fn empty_shared_directory_round_trips() {
    let root = tempdir().unwrap();
    let sender = root.path().join("sender");
    let receiver = root.path().join("receiver");
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();

    let api = Receiver::open(&receiver).unwrap();
    let publisher = Receiver::open(&sender).unwrap();
    let allowed = [api.device_id().unwrap()];
    let share = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    assert_eq!(api.sync(&share.info().pairing).await.unwrap(), 0);
    assert!(api.index().unwrap().unwrap().files.is_empty());
    share.stop().await.unwrap();
}
