use std::{fs, net::SocketAddr, path::Path};

use rustsync::{FolderReplica, Receiver, ShareCodeKind};
use tempfile::tempdir;

fn backup(root: &Path, kind: &str, name: &str) -> String {
    fs::read_dir(root.join(".RustSync").join(kind))
        .unwrap()
        .filter_map(Result::ok)
        .find_map(|directory| fs::read_to_string(directory.path().join(name)).ok())
        .unwrap()
}

#[tokio::test]
async fn one_listener_serves_multiple_folders_and_replicates_later_changes_on_disk() {
    let temp = tempdir().unwrap();
    let publisher = Receiver::open(&temp.path().join("publisher")).unwrap();
    publisher.set_device_name("Workstation".into());
    let client = Receiver::open(&temp.path().join("client")).unwrap();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let node = publisher.start_peer(bind).await.unwrap();

    let source = temp.path().join("source");
    let other = temp.path().join("other");
    let target = temp.path().join("selected");
    for folder in [&source, &other, &target] {
        fs::create_dir(folder).unwrap();
    }
    fs::write(source.join("first.txt"), "first version").unwrap();
    fs::write(other.join("other.txt"), "other share").unwrap();
    let share = publisher.host_folder(&source).await.unwrap();
    let second_share = publisher.host_folder(&other).await.unwrap();
    assert_eq!(share.info().await.unwrap().listen_addr, node.bound());
    assert_eq!(second_share.info().await.unwrap().listen_addr, node.bound());

    let code = share.share_code(ShareCodeKind::Temporary).await.unwrap();
    let replica = FolderReplica::open(&client, &target).unwrap();
    replica.sync(&code, true, false).await.unwrap();
    assert_eq!(
        fs::read_to_string(target.join("first.txt")).unwrap(),
        "first version"
    );
    assert!(replica.local_path("first.txt").unwrap().is_file());
    assert_eq!(
        replica.index().unwrap().unwrap().publisher_name.as_deref(),
        Some("Workstation")
    );
    let pairing = replica.index().unwrap().unwrap().peer;

    fs::write(source.join(".RustSync").join("private.txt"), "private").unwrap();
    fs::create_dir(source.join("nested")).unwrap();
    fs::write(
        source.join("nested").join("second.txt"),
        "added after joining",
    )
    .unwrap();
    share.refresh(false).await.unwrap();
    assert_eq!(share.info().await.unwrap().files, 2);
    assert_eq!(replica.sync(&pairing, true, false).await.unwrap().files, 2);
    assert_eq!(
        fs::read_to_string(target.join("nested").join("second.txt")).unwrap(),
        "added after joining"
    );

    assert!(replica.release("nested/second.txt").await.unwrap() > 0);
    replica.sync(&pairing, true, false).await.unwrap();
    assert!(!target.join("nested").join("second.txt").exists());
    replica.download("nested/second.txt").await.unwrap();
    assert!(replica.local_path("nested/second.txt").unwrap().is_file());
    assert!(replica.backup_deleted().unwrap());
    replica.set_backup_deleted(false).unwrap();
    assert!(
        !FolderReplica::open(&client, &target)
            .unwrap()
            .backup_deleted()
            .unwrap()
    );

    fs::write(target.join("first.txt"), "edited on receiver").unwrap();
    fs::write(source.join("first.txt"), "updated by publisher").unwrap();
    replica.sync(&pairing, true, true).await.unwrap();
    assert_eq!(
        backup(&target, "conflicts", "first.txt"),
        "edited on receiver"
    );
    assert_eq!(
        fs::read_to_string(target.join("first.txt")).unwrap(),
        "updated by publisher"
    );

    fs::remove_file(source.join("first.txt")).unwrap();
    replica.sync(&pairing, true, false).await.unwrap();
    assert!(!target.join("first.txt").exists());
    assert_eq!(
        backup(&target, "deleted", "first.txt"),
        "updated by publisher"
    );
    fs::remove_file(source.join("nested").join("second.txt")).unwrap();
    replica.sync(&pairing, false, false).await.unwrap();
    assert!(!target.join("nested").join("second.txt").exists());

    let replacement = publisher.start_peer(bind).await;
    assert!(replacement.is_err());
    node.stop().await.unwrap();
    let resumed = publisher.start_peer(bind).await.unwrap();
    assert_eq!(share.info().await.unwrap().listen_addr, resumed.bound());
    client.set_direct_hosts(&[resumed.bound()]).unwrap();
    fs::write(source.join("after.txt"), "after rebinding").unwrap();
    replica.sync(&pairing, true, false).await.unwrap();
    assert_eq!(
        fs::read_to_string(target.join("after.txt")).unwrap(),
        "after rebinding"
    );

    let other_code = second_share
        .share_code(ShareCodeKind::Permanent)
        .await
        .unwrap();
    let other_target = temp.path().join("other-target");
    fs::create_dir(&other_target).unwrap();
    let other_replica = FolderReplica::open(&client, &other_target).unwrap();
    other_replica.sync(&other_code, true, false).await.unwrap();
    assert!(other_target.join("other.txt").is_file());
    assert!(!other_target.join("after.txt").exists());
    resumed.stop().await.unwrap();
}
