use std::{fs, net::SocketAddr};

use rustsync::{Receiver, ShareCodeKind};
use tempfile::tempdir;

#[tokio::test]
async fn a_permanent_code_can_be_shared_before_a_receiver_exists() {
    let root = tempdir().unwrap();
    let folder = root.path().join("shared");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("file.txt"), "share code contents").unwrap();
    let state = root.path().join("publisher");
    let sender = Receiver::open(&state).unwrap();
    let share = sender
        .create_share(&folder, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    assert!(share.current_info().await.unwrap().allowed.is_empty());
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let plain_pairing = share.info().pairing.clone();
    let first = Receiver::open(&root.path().join("first")).unwrap();
    let second = Receiver::open(&root.path().join("second")).unwrap();
    assert!(first.sync(&plain_pairing).await.is_err());
    assert_eq!(first.sync(&code).await.unwrap(), 1);
    assert_eq!(second.sync(&code).await.unwrap(), 1);
    assert_eq!(share.current_info().await.unwrap().allowed.len(), 2);
    assert_eq!(
        fs::read_to_string(first.get("file.txt").await.unwrap()).unwrap(),
        "share code contents"
    );
    let bind: SocketAddr = share.info().listen_addr;
    share.stop().await.unwrap();

    let restarted = Receiver::open(&state)
        .unwrap()
        .create_share(&folder, bind)
        .await
        .unwrap();
    assert_eq!(
        restarted
            .share_code(ShareCodeKind::Permanent)
            .await
            .unwrap(),
        code
    );
    assert_eq!(first.sync(&plain_pairing).await.unwrap(), 1);
    restarted.stop().await.unwrap();

    let other_folder = root.path().join("other");
    fs::create_dir(&other_folder).unwrap();
    let other = sender.create_share(&other_folder, bind).await.unwrap();
    assert!(first.sync(&code).await.is_err());
    assert!(first.sync(&plain_pairing).await.is_err());
    other.stop().await.unwrap();
}

#[tokio::test]
async fn a_temporary_code_expires_and_only_enrolls_one_device() {
    let root = tempdir().unwrap();
    let folder = root.path().join("shared");
    let state = root.path().join("publisher");
    fs::create_dir(&folder).unwrap();
    let sender = Receiver::open(&state).unwrap();
    let share = sender
        .create_share(&folder, "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let expired = share.share_code(ShareCodeKind::Temporary).await.unwrap();
    rusqlite::Connection::open(state.join("index.sqlite3"))
        .unwrap()
        .execute("UPDATE share_codes SET expires_at = unixepoch() - 1", [])
        .unwrap();
    let first = Receiver::open(&root.path().join("first")).unwrap();
    let second = Receiver::open(&root.path().join("second")).unwrap();
    assert!(first.sync(&expired).await.is_err());
    let code = share.share_code(ShareCodeKind::Temporary).await.unwrap();
    let (a, b) = tokio::join!(first.sync(&code), second.sync(&code));
    assert_ne!(a.is_ok(), b.is_ok());
    let (winner, other) = if a.is_ok() {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(winner.sync(&code).await.unwrap(), 0);
    assert!(other.sync(&code).await.is_err());
    assert_eq!(winner.sync(&share.info().pairing).await.unwrap(), 0);
    assert_eq!(
        share.current_info().await.unwrap().allowed,
        [winner.device_id().unwrap()]
    );
    share.stop().await.unwrap();
}
