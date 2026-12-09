use std::{fs, net::SocketAddr};

use rustsync::Receiver;
use tempfile::tempdir;

#[tokio::test]
async fn publisher_requires_an_authorized_device() {
    let root = tempdir().unwrap();
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    let publisher = Receiver::open(&root.path().join("publisher")).unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();

    for allowed in [vec![], vec!["invalid-device-id".into()]] {
        assert!(
            publisher
                .start_share(&shared, bind, &allowed)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn publication_can_stop_and_restart_on_the_same_address() {
    let root = tempdir().unwrap();
    let shared = root.path().join("shared");
    fs::create_dir(&shared).unwrap();
    fs::write(shared.join("first.txt"), b"first payload").unwrap();
    let publisher = Receiver::open(&root.path().join("publisher")).unwrap();
    let receiver = Receiver::open(&root.path().join("receiver")).unwrap();
    let allowed = [receiver.device_id().unwrap()];

    let active = publisher
        .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
        .await
        .unwrap();
    let info = active.info().clone();
    assert_eq!(info.files, 1);
    let unauthorized = Receiver::open(&root.path().join("unauthorized")).unwrap();
    assert!(unauthorized.sync(&info.pairing).await.is_err());
    assert!(unauthorized.index().unwrap().is_none());
    assert_eq!(receiver.sync(&info.pairing).await.unwrap(), 1);
    let downloaded = receiver.get("first.txt").await.unwrap();
    assert_eq!(fs::read(&downloaded).unwrap(), b"first payload");

    active.stop().await.unwrap();
    assert_eq!(receiver.index().unwrap().unwrap().files.len(), 1);
    fs::write(shared.join("second.txt"), b"second payload").unwrap();
    let (_, address) = info.pairing.split_once('@').unwrap();
    let address: SocketAddr = address.parse().unwrap();
    let restarted = publisher
        .start_share(&shared, address, &allowed)
        .await
        .unwrap();
    assert_eq!(restarted.info().pairing, info.pairing);
    assert_eq!(restarted.info().files, 2);
    assert_eq!(receiver.sync(&info.pairing).await.unwrap(), 2);
    restarted.stop().await.unwrap();
}
