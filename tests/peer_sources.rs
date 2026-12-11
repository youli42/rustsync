use std::fs;

use rustsync::{Receiver, ShareCodeKind};
use tempfile::tempdir;

#[tokio::test]
async fn members_exchange_index_and_pull_from_each_other_without_the_origin() {
    let root = tempdir().unwrap();
    let directory = root.path().join("shared");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("from-b.txt"), b"cached by B").unwrap();
    fs::write(directory.join("from-c.txt"), b"cached by C").unwrap();
    let a = Receiver::open(&root.path().join("a")).unwrap();
    let b = Receiver::open(&root.path().join("b")).unwrap();
    let c = Receiver::open(&root.path().join("c")).unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let origin = a.create_share(&directory, bind).await.unwrap();
    let b_node = b.start_peer(bind).await.unwrap();
    let c_node = c.start_peer(bind).await.unwrap();
    let code = origin.share_code(ShareCodeKind::Permanent).await.unwrap();
    let pairing = origin.info().pairing.clone();

    assert_eq!(b.sync(&code).await.unwrap(), 2);
    assert_eq!(c.sync(&code).await.unwrap(), 2);
    assert!(b.index().unwrap().unwrap().peers.is_empty());
    assert_eq!(
        fs::read(b.get("from-b.txt").await.unwrap()).unwrap(),
        b"cached by B"
    );
    assert_eq!(
        fs::read(c.get("from-c.txt").await.unwrap()).unwrap(),
        b"cached by C"
    );
    // C learned B from the origin. B learns C directly, before its next index refresh.
    c.get("from-b.txt").await.unwrap();
    assert_eq!(b.index().unwrap().unwrap().peers, [c.device_id().unwrap()]);
    c.release("from-b.txt").unwrap();

    fs::write(directory.join("new.txt"), b"new signed index").unwrap();
    assert_eq!(b.sync(&pairing).await.unwrap(), 3);
    origin.stop().await.unwrap();

    assert_eq!(c.sync(&pairing).await.unwrap(), 3);
    assert!(
        c.index()
            .unwrap()
            .unwrap()
            .files
            .iter()
            .any(|file| file.path == "new.txt")
    );
    assert_eq!(
        fs::read(c.get("from-b.txt").await.unwrap()).unwrap(),
        b"cached by B"
    );
    assert_eq!(
        fs::read(b.get("from-c.txt").await.unwrap()).unwrap(),
        b"cached by C"
    );

    let stranger = Receiver::open(&root.path().join("stranger")).unwrap();
    assert!(stranger.sync(&b_node.pairing()).await.is_err());
    b_node.stop().await.unwrap();
    c_node.stop().await.unwrap();
}

#[tokio::test]
async fn member_falls_through_to_a_second_cache_if_the_first_released_the_file() {
    let root = tempdir().unwrap();
    let directory = root.path().join("shared");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("file.txt"), b"available elsewhere").unwrap();
    let origin_device = Receiver::open(&root.path().join("origin")).unwrap();
    let first = Receiver::open(&root.path().join("first")).unwrap();
    let second = Receiver::open(&root.path().join("second")).unwrap();
    let reader = Receiver::open(&root.path().join("reader")).unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let origin = origin_device.create_share(&directory, bind).await.unwrap();
    let first_node = first.start_peer(bind).await.unwrap();
    let second_node = second.start_peer(bind).await.unwrap();
    let code = origin.share_code(ShareCodeKind::Permanent).await.unwrap();
    for member in [&first, &second, &reader] {
        member.sync(&code).await.unwrap();
    }
    first.get("file.txt").await.unwrap();
    second.get("file.txt").await.unwrap();
    let preferred = &reader.index().unwrap().unwrap().peers[0];
    let preferred = if *preferred == first.device_id().unwrap() {
        &first
    } else {
        &second
    };
    preferred.release("file.txt").unwrap();
    origin.stop().await.unwrap();
    assert_eq!(
        fs::read(reader.get("file.txt").await.unwrap()).unwrap(),
        b"available elsewhere"
    );
    first_node.stop().await.unwrap();
    second_node.stop().await.unwrap();
}
