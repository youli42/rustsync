use std::{fs, net::SocketAddr, path::Path};

use rustsync::{FolderReplica, Receiver, ShareCodeKind};
use tempfile::tempdir;

fn archived(root: &Path, relative: &str) -> Vec<String> {
    let path = Path::new(relative);
    let dir = root.join(".RustSync/backup").join(path.parent().unwrap());
    let stem = path.file_stem().unwrap().to_string_lossy();
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|item| {
            item.file_name()
                .to_string_lossy()
                .starts_with(&format!("{stem}-"))
                && item.path().extension() == path.extension()
        })
        .map(|item| fs::read_to_string(item.path()).unwrap())
        .collect()
}

fn backup(root: &Path, kind: &str, name: &str) -> String {
    fs::read_dir(root.join(".RustSync").join(kind))
        .unwrap()
        .filter_map(Result::ok)
        .find_map(|directory| fs::read_to_string(directory.path().join(name)).ok())
        .unwrap()
}

#[tokio::test]
async fn index_failure_is_reported_to_the_receiver_and_retry_works() {
    let temp = tempdir().unwrap();
    let publisher = Receiver::open(&temp.path().join("publisher")).unwrap();
    let client = Receiver::open(&temp.path().join("client")).unwrap();
    let _listener = publisher
        .start_peer("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("hello.txt"), "hello").unwrap();
    let share = publisher.host_folder(&source).await.unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let replica = FolderReplica::open(&client, &target).unwrap();
    let db = rusqlite::Connection::open(source.join(".RustSync/index.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_revision BEFORE INSERT ON origin_revisions
         BEGIN SELECT RAISE(FAIL, 'private database detail'); END;",
    )
    .unwrap();

    let error = format!("{:#}", replica.join_directory(&code).await.unwrap_err());
    assert!(error.contains("发布端生成文件索引失败"), "{error}");
    assert!(!error.contains("private database detail"));
    assert!(replica.index().unwrap().is_none());

    db.execute_batch("DROP TRIGGER fail_revision").unwrap();
    replica.join_directory(&code).await.unwrap();
    assert_eq!(replica.index().unwrap().unwrap().files.len(), 1);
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

    replica
        .set_sync_mode(rustsync::SyncMode::Selective)
        .unwrap();
    assert!(replica.release("nested/second.txt").await.unwrap() > 0);
    replica.sync(&pairing, true, false).await.unwrap();
    assert!(!target.join("nested").join("second.txt").exists());
    replica.download("nested/second.txt").await.unwrap();
    replica.set_sync_mode(rustsync::SyncMode::Full).unwrap();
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
    assert_eq!(archived(&target, "first.txt"), ["updated by publisher"]);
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

#[tokio::test]
async fn subscribed_replicas_keep_presence_report_names_and_can_invite_another_device() {
    use rustsync::SyncMode;
    use std::{
        fs::{File, FileTimes},
        io::{Seek, SeekFrom, Write},
        time::{Duration, UNIX_EPOCH},
    };

    let temp = tempdir().unwrap();
    let publisher = Receiver::open(&temp.path().join("publisher")).unwrap();
    publisher.set_device_name("Office".into());
    let client = Receiver::open(&temp.path().join("member")).unwrap();
    client.set_device_name("Laptop".into());
    let other = Receiver::open(&temp.path().join("other")).unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let owner_node = publisher.start_peer(bind).await.unwrap();
    let member_node = client.start_peer(bind).await.unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    let other_target = temp.path().join("third-target");
    for folder in [&source, &target, &other_target] {
        fs::create_dir(folder).unwrap();
    }
    let size = 4 * 1024 * 1024;
    let path = source.join("photo.jpg");
    let image_bytes = vec![0x47; size];
    fs::write(&path, &image_bytes).unwrap();
    let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let times = FileTimes::new().set_modified(modified);
    #[cfg(windows)]
    let (times, created) = {
        use std::os::windows::fs::FileTimesExt;
        let created = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        (times.set_created(created), created)
    };
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(times)
        .unwrap();

    let share = publisher.host_folder(&source).await.unwrap();
    share.set_sync_mode(SyncMode::Selective).unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    assert_eq!(
        Receiver::invitation_mode(&code).unwrap(),
        Some(SyncMode::Selective)
    );
    let replica = FolderReplica::open(&client, &target).unwrap();
    replica.set_sync_mode(SyncMode::Selective).unwrap();
    assert_eq!(
        replica
            .sync(&code, true, true)
            .await
            .unwrap()
            .downloaded_bytes,
        0
    );
    let index = replica.index().unwrap().unwrap();
    assert_eq!(index.files[0].modified_ms, Some(1_700_000_000_000));
    assert!(!index.files[0].local);
    assert!(!target.join("photo.jpg").exists());
    let client_id = client.device_id().unwrap();
    assert_eq!(
        share
            .info()
            .await
            .unwrap()
            .member_names
            .get(&client_id)
            .map(String::as_str),
        Some("Laptop")
    );

    let registration = replica.serve();
    let mut connections = publisher.direct_peers();
    tokio::time::timeout(
        Duration::from_secs(9),
        connections.wait_for(|peers| peers.contains_key(&client_id)),
    )
    .await
    .unwrap()
    .unwrap();
    let owner_id = publisher.device_id().unwrap();
    tokio::time::timeout(
        Duration::from_secs(9),
        client
            .direct_peers()
            .wait_for(|peers| peers.contains_key(&owner_id)),
    )
    .await
    .unwrap()
    .unwrap();
    let mut changes = publisher.direct_peers();
    changes.borrow_and_update();
    // The subscription stays visible across a keepalive, with no file/index request in flight.
    assert!(
        tokio::time::timeout(Duration::from_secs(12), changes.changed())
            .await
            .is_err()
    );

    let alternate_code = replica.share_code(ShareCodeKind::Temporary).await.unwrap();
    let third = FolderReplica::open(&other, &other_target).unwrap();
    assert_eq!(
        third
            .sync(&alternate_code, true, false)
            .await
            .unwrap()
            .files,
        1
    );
    assert_eq!(
        fs::read(other_target.join("photo.jpg")).unwrap(),
        image_bytes
    );

    let before = publisher.transfer_status().synced_bytes;
    assert_eq!(replica.download("photo.jpg").await.unwrap(), size as u64);
    assert_eq!(fs::read(target.join("photo.jpg")).unwrap(), image_bytes);
    let local_meta = fs::metadata(target.join("photo.jpg")).unwrap();
    assert_eq!(local_meta.modified().unwrap(), modified);
    #[cfg(windows)]
    assert_eq!(local_meta.created().unwrap(), created);
    assert_eq!(client.transfer_status().synced_bytes, size as u64);
    assert_eq!(
        publisher.transfer_status().synced_bytes - before,
        size as u64
    );

    client.set_device_name("Renamed Laptop".into());
    publisher.set_device_name("Renamed Office".into());
    let mut edit = File::options().write(true).open(&path).unwrap();
    edit.seek(SeekFrom::Start(100)).unwrap();
    edit.write_all(&[0x48]).unwrap();
    drop(edit);
    let report = replica.sync(&index.peer, true, false).await.unwrap();
    assert_eq!(report.downloaded_bytes, 0);
    let current = replica.index().unwrap().unwrap();
    assert_eq!(current.publisher_name.as_deref(), Some("Renamed Office"));
    assert_eq!(
        share
            .info()
            .await
            .unwrap()
            .member_names
            .get(&client_id)
            .map(String::as_str),
        Some("Renamed Laptop")
    );
    assert!(!current.files[0].local);
    let downloaded = replica.download("photo.jpg").await.unwrap();
    assert!(
        downloaded < size as u64,
        "expected delta transfer, transferred {downloaded}"
    );
    let total = client.transfer_status();
    assert_eq!(total.synced_bytes, 2 * size as u64);
    assert_eq!(total.received_bytes, size as u64 + downloaded);
    assert_eq!(fs::read(target.join("photo.jpg")).unwrap()[100], 0x48);

    drop(registration);
    member_node.stop().await.unwrap();
    owner_node.stop().await.unwrap();
}

#[tokio::test]
async fn member_changes_are_published_and_the_source_can_offload_and_restore_a_verified_file() {
    use rustsync::{Availability, StorageOptions};
    let temp = tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("replica");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let publisher = Receiver::open(&temp.path().join("owner")).unwrap();
    let member = Receiver::open(&temp.path().join("member")).unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let owner_node = publisher.start_peer(bind).await.unwrap();
    let member_node = member.start_peer(bind).await.unwrap();
    let share = publisher.host_folder(&source).await.unwrap();
    share
        .set_storage_options(StorageOptions {
            idle_days: 7,
            thumbnails: true,
            metadata: true,
            ..Default::default()
        })
        .unwrap();
    let replica = FolderReplica::open(&member, &target).unwrap();
    let options = StorageOptions {
        idle_days: 7,
        thumbnails: true,
        metadata: true,
        ..Default::default()
    };
    replica.set_storage_options(options).unwrap();
    let registration = replica.serve();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    replica.sync(&code, true, false).await.unwrap();
    let pairing = replica.index().unwrap().unwrap().peer;

    fs::create_dir(target.join("Pictures")).unwrap();
    let image = image::RgbImage::from_pixel(8, 4, image::Rgb([10, 90, 150]));
    image.save(target.join("Pictures/photo.png")).unwrap();
    let contents = fs::read(target.join("Pictures/photo.png")).unwrap();
    replica.sync(&pairing, true, false).await.unwrap();
    assert_eq!(
        fs::read(source.join("Pictures/photo.png")).unwrap(),
        contents
    );
    // Image details are produced after the directory has been published.
    share.refresh(false).await.unwrap();
    let info = share.info().await.unwrap();
    assert_eq!(info.entries[0].dimensions, Some([8, 4]));
    assert_eq!(info.entries[0].holders, [member.device_id().unwrap()]);

    replica.rename("Pictures", "Photos").await.unwrap();
    replica.sync(&pairing, true, false).await.unwrap();
    assert!(source.join("Photos/photo.png").exists());
    assert!(!source.join("Pictures").exists());
    assert!(replica.local_path("Photos/photo.png").is_ok());

    share.set_policy("Photos", Availability::Online).unwrap();
    assert_eq!(
        share.release("Photos/photo.png").await.unwrap(),
        contents.len() as u64
    );
    assert!(!source.join("Photos/photo.png").exists());
    share.refresh(true).await.unwrap();
    let status = &share.info().await.unwrap().entries[0];
    assert!(!status.local);
    assert!(status.has_preview);
    assert!(
        !share
            .offline_preview("Photos/photo.png")
            .unwrap()
            .is_empty()
    );
    replica
        .set_sync_mode(rustsync::SyncMode::Selective)
        .unwrap();
    assert!(replica.release("Photos/photo.png").await.is_err());

    share.set_policy("Photos", Availability::Pinned).unwrap();
    assert!(share.download("Photos/photo.png").await.unwrap() > 0);
    assert_eq!(fs::read(source.join("Photos/photo.png")).unwrap(), contents);
    assert!(share.info().await.unwrap().entries[0].pinned);
    replica
        .set_policy("Photos/photo.png", Availability::Online)
        .unwrap();
    replica.release("Photos/photo.png").await.unwrap();
    assert!(!target.join("Photos/photo.png").exists());
    assert!(
        !replica
            .offline_preview("Photos/photo.png")
            .unwrap()
            .is_empty()
    );
    drop(registration);
    member_node.stop().await.unwrap();
    owner_node.stop().await.unwrap();
}

#[tokio::test]
async fn source_can_offload_to_an_outbound_only_replica_and_restore_over_the_same_connection() {
    use std::time::Duration;
    let temp = tempdir().unwrap();
    let publisher = Receiver::open(&temp.path().join("publisher")).unwrap();
    let member = Receiver::open(&temp.path().join("member")).unwrap();
    publisher.set_device_name("Publisher".into());
    member.set_device_name("Outbound-only member".into());
    let listener = publisher
        .start_peer("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("replica");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let contents = b"Only delete after the remote file is verified.";
    fs::write(source.join("report.txt"), contents).unwrap();
    let share = publisher.host_folder(&source).await.unwrap();
    assert!(share.release("report.txt").await.is_err());
    assert!(source.join("report.txt").is_file());

    let replica = FolderReplica::open(&member, &target).unwrap();
    let _registration = replica.serve();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    replica.sync(&code, true, false).await.unwrap();
    let member_id = member.device_id().unwrap();
    tokio::time::timeout(
        Duration::from_secs(8),
        publisher
            .direct_peers()
            .wait_for(|peers| peers.contains_key(&member_id)),
    )
    .await
    .unwrap()
    .unwrap();

    let status = share.info().await.unwrap().entries.remove(0);
    assert_eq!(status.holders, [member_id]);
    let cache = target.join(".RustSync/cache").join(status.content_hash);
    fs::remove_file(&cache).unwrap();
    // An inventory can be stale. A different body of exactly the same size must not count.
    fs::write(target.join("report.txt"), vec![b'x'; contents.len()]).unwrap();
    assert!(share.release("report.txt").await.is_err());
    assert_eq!(fs::read(source.join("report.txt")).unwrap(), contents);
    assert!(!cache.exists());
    fs::write(target.join("report.txt"), contents).unwrap();
    assert_eq!(
        share.release("report.txt").await.unwrap(),
        contents.len() as u64
    );
    assert!(cache.is_file());
    assert!(!source.join("report.txt").exists());
    replica
        .set_sync_mode(rustsync::SyncMode::Selective)
        .unwrap();
    assert!(replica.release("report.txt").await.is_err());

    assert_eq!(
        share.download("report.txt").await.unwrap(),
        contents.len() as u64
    );
    assert_eq!(fs::read(source.join("report.txt")).unwrap(), contents);
    replica.release("report.txt").await.unwrap();
    // The last inventory still advertises a copy, but the actual connection is gone.
    drop(_registration);
    tokio::time::timeout(
        Duration::from_secs(8),
        publisher.direct_peers().wait_for(|peers| peers.is_empty()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(publisher.shared_connections().borrow().is_empty());
    let failure = tokio::time::timeout(Duration::from_millis(500), share.release("report.txt"))
        .await
        .unwrap()
        .unwrap_err();
    assert!(failure.to_string().contains("没有已连接"));
    assert_eq!(fs::read(source.join("report.txt")).unwrap(), contents);
    listener.stop().await.unwrap();
}

#[tokio::test]
async fn inventories_survive_reopening_and_only_count_the_indexed_version() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("data"), "one").unwrap();
    let owner = Receiver::open(&temp.path().join("owner")).unwrap();
    let member = Receiver::open(&temp.path().join("member")).unwrap();
    let node = owner
        .start_peer("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let share = owner.host_folder(&source).await.unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let folder = FolderReplica::open(&member, &target).unwrap();
    folder.sync(&code, true, true).await.unwrap();
    let member_id = member.device_id().unwrap();
    let owner_id = owner.device_id().unwrap();
    let before = share.info().await.unwrap();
    assert!(before.inventory_times[&member_id] > 0);
    drop(folder);
    drop(share);
    let share = owner.host_folder(&source).await.unwrap();
    let reopened = share.info().await.unwrap();
    assert_eq!(before.inventory_times, reopened.inventory_times);
    assert_eq!(
        reopened.entries[0].holders,
        std::slice::from_ref(&member_id)
    );
    let folder = FolderReplica::open(&member, &target).unwrap();
    let index = folder.index().unwrap().unwrap();
    assert_eq!(index.files[0].holders, std::slice::from_ref(&owner_id));
    assert!(index.inventory_times[&owner_id] > 0);
    folder.set_sync_mode(rustsync::SyncMode::Selective).unwrap();
    folder.release("data").await.unwrap();
    folder.sync(&index.peer, true, false).await.unwrap();
    assert!(share.info().await.unwrap().entries[0].holders.is_empty());
    folder.download("data").await.unwrap();
    folder.sync(&index.peer, true, false).await.unwrap();
    assert_eq!(share.info().await.unwrap().entries[0].holders, [member_id]);
    fs::write(source.join("data"), "version two").unwrap();
    share.refresh(true).await.unwrap();
    assert!(share.info().await.unwrap().entries[0].holders.is_empty());
    node.stop().await.unwrap();
}

#[tokio::test]
async fn publisher_restores_from_another_member_when_reserved_body_is_unavailable() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("source");
    let first = temp.path().join("first");
    let other = temp.path().join("other");
    for dir in [&source, &first, &other] {
        fs::create_dir(dir).unwrap();
    }
    fs::write(source.join("data"), "verified").unwrap();
    let owner = Receiver::open(&temp.path().join("owner")).unwrap();
    let a = Receiver::open(&temp.path().join("a")).unwrap();
    let b = Receiver::open(&temp.path().join("b")).unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let _nodes = [
        owner.start_peer(bind).await.unwrap(),
        a.start_peer(bind).await.unwrap(),
        b.start_peer(bind).await.unwrap(),
    ];
    let share = owner.host_folder(&source).await.unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let a = FolderReplica::open(&a, &first).unwrap();
    let b = FolderReplica::open(&b, &other).unwrap();
    let _servers = [a.serve(), b.serve()];
    a.sync(&code, true, true).await.unwrap();
    b.sync(&code, true, true).await.unwrap();
    share.release("data").await.unwrap();
    let hash = &share.info().await.unwrap().entries[0].content_hash;
    a.set_sync_mode(rustsync::SyncMode::Selective).unwrap();
    let reserved = if a.release("data").await.is_err() {
        &first
    } else {
        a.download("data").await.unwrap();
        &other
    };
    fs::write(reserved.join(".RustSync/cache").join(hash), "damaged!").unwrap();
    share.download("data").await.unwrap();
    assert_eq!(fs::read(source.join("data")).unwrap(), b"verified");
}

#[tokio::test]
async fn stopping_a_live_download_skips_periodic_retry_until_manual_restart() {
    use std::time::Duration;
    let temp = tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let data = vec![37; 8 * 1024 * 1024];
    fs::write(source.join("large.bin"), &data).unwrap();
    let owner = Receiver::open(&temp.path().join("owner")).unwrap();
    let member = Receiver::open(&temp.path().join("member")).unwrap();
    let _node = owner
        .start_peer("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let share = owner.host_folder(&source).await.unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let folder = FolderReplica::open(&member, &target).unwrap();
    folder.set_sync_mode(rustsync::SyncMode::Selective).unwrap();
    folder.sync(&code, true, true).await.unwrap();
    let index = folder.index().unwrap().unwrap();
    assert!(!index.files[0].local);
    let path = "large.bin";
    let mut job = std::pin::pin!(folder.download(path));
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            tokio::select! {
                result = &mut job => panic!("download finished before cancellation: {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
            if member
                .transfer_status()
                .active
                .iter()
                .any(|t| t.path == path && !t.upload && t.processed > 0)
            {
                assert!(folder.cancel_download(path, false));
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(job.await.unwrap_err().to_string(), "下载已停止");
    assert!(member.transfer_status().active.is_empty());
    assert!(!target.join(path).exists());
    folder.set_sync_mode(rustsync::SyncMode::Full).unwrap();
    folder.sync(&index.peer, true, false).await.unwrap();
    assert!(!target.join(path).exists());
    folder.download(path).await.unwrap();
    assert_eq!(fs::read(target.join(path)).unwrap(), data);
}

#[tokio::test]
async fn selective_sync_fetches_existing_image_index_and_respects_remote_generation() {
    use rustsync::{StorageOptions, SyncMode};
    let temp = tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    image::RgbImage::from_pixel(32, 13, image::Rgb([0, 140, 90]))
        .save(source.join("sample.png"))
        .unwrap();
    let owner = Receiver::open(&temp.path().join("owner")).unwrap();
    let node = owner
        .start_peer("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let share = owner.host_folder(&source).await.unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let options = StorageOptions {
        thumbnails: true,
        metadata: true,
        ..Default::default()
    };
    assert!(!share.storage_options().unwrap().generate_for_peers);
    for mode in ["denied", "generated", "cached"] {
        let target = temp.path().join(mode);
        fs::create_dir(&target).unwrap();
        let client = Receiver::open(&temp.path().join(format!("client-{mode}"))).unwrap();
        let folder = FolderReplica::open(&client, &target).unwrap();
        folder.set_sync_mode(SyncMode::Selective).unwrap();
        folder.set_storage_options(options).unwrap();
        share
            .set_storage_options(match mode {
                "generated" => StorageOptions {
                    generate_for_peers: true,
                    ..Default::default()
                },
                "cached" => options,
                _ => StorageOptions::default(),
            })
            .unwrap();
        share.refresh(true).await.unwrap();
        let result = folder.sync(&code, true, true).await.unwrap();
        assert_eq!(result.downloaded_bytes, 0);
        drop(folder);
        let folder = FolderReplica::open(&client, &target).unwrap();
        let index = folder.index().unwrap().unwrap();
        let file = &index.files[0];
        assert!(!file.local && !target.join("sample.png").exists());
        assert_eq!(file.has_preview, mode != "denied", "{mode}");
        assert_eq!(
            file.dimensions,
            (mode != "denied").then_some([32, 13]),
            "{mode}"
        );
        assert_eq!(
            folder.offline_preview("sample.png").is_ok(),
            mode != "denied"
        );
        assert_eq!(client.transfer_status().received_bytes, 0);
        if mode == "denied" {
            share
                .set_storage_options(StorageOptions {
                    generate_for_peers: true,
                    ..Default::default()
                })
                .unwrap();
            folder.sync_index_only(&index.peer).await.unwrap();
            let refreshed = folder.index().unwrap().unwrap();
            assert!(refreshed.files[0].has_preview);
            assert!(!refreshed.files[0].local);
            assert!(!target.join("sample.png").exists());
        }
        if mode == "generated" {
            let status = share.info().await.unwrap();
            assert!(!status.entries[0].has_preview);
            assert!(status.entries[0].dimensions.is_none());
        }
    }
    node.stop().await.unwrap();
}

#[tokio::test]
async fn additions_under_online_only_folders_survive_sync_and_restart() {
    use rustsync::{Availability, SyncMode};
    let temp = tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    fs::create_dir(&source).unwrap();
    fs::create_dir_all(target.join("sub")).unwrap();
    let owner = Receiver::open(&temp.path().join("owner")).unwrap();
    let client = Receiver::open(&temp.path().join("client")).unwrap();
    let node = owner
        .start_peer("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let share = owner.host_folder(&source).await.unwrap();
    share.set_policy("", Availability::Online).unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let folder = FolderReplica::open(&client, &target).unwrap();
    folder.set_sync_mode(SyncMode::Selective).unwrap();
    folder.set_policy("sub", Availability::Online).unwrap();
    folder.sync(&code, true, false).await.unwrap();
    fs::write(target.join("sub/new"), b"keep me").unwrap();
    assert_eq!(
        folder
            .sync(&code, true, false)
            .await
            .unwrap()
            .downloaded_bytes,
        0
    );
    assert!(folder.index().unwrap().unwrap().files[0].local);
    drop(folder);
    let folder = FolderReplica::open(&client, &target).unwrap();
    folder.sync(&code, true, true).await.unwrap();
    share.expire().await.unwrap();
    assert_eq!(fs::read(target.join("sub/new")).unwrap(), b"keep me");
    assert_eq!(fs::read(source.join("sub/new")).unwrap(), b"keep me");
    folder.set_policy("sub", Availability::Online).unwrap();
    folder.release("sub/new").await.unwrap();
    fs::write(target.join("sub/new"), b"keep me").unwrap();
    folder.sync(&code, true, false).await.unwrap();
    assert_eq!(fs::read(target.join("sub/new")).unwrap(), b"keep me");
    assert!(folder.index().unwrap().unwrap().files[0].local);
    node.stop().await.unwrap();
}

#[tokio::test]
async fn delete_checks_versions_and_archives_per_device_even_after_reconnect() {
    let temp = tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    let other = temp.path().join("other");
    fs::create_dir_all(source.join("docs/sub")).unwrap();
    fs::create_dir(&target).unwrap();
    fs::create_dir(&other).unwrap();
    let path = "docs/sub/report.txt";
    fs::write(source.join(path), "version one").unwrap();
    fs::write(source.join("docs/other.txt"), "second").unwrap();
    let owner = Receiver::open(&temp.path().join("owner")).unwrap();
    let node = owner
        .start_peer("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let share = owner.host_folder(&source).await.unwrap();
    let code = share.share_code(ShareCodeKind::Permanent).await.unwrap();
    let client = Receiver::open(&temp.path().join("client")).unwrap();
    let folder = FolderReplica::open(&client, &target).unwrap();
    let third = Receiver::open(&temp.path().join("third")).unwrap();
    let offline = FolderReplica::open(&third, &other).unwrap();
    folder.sync(&code, true, false).await.unwrap();
    offline.sync(&code, true, false).await.unwrap();
    let expected = folder
        .index()
        .unwrap()
        .unwrap()
        .files
        .into_iter()
        .map(|e| (e.path, e.content_hash))
        .collect();
    fs::write(source.join(path), "new changes").unwrap();
    assert!(folder.delete_everywhere("docs", &expected).await.is_err());
    assert_eq!(
        fs::read_to_string(source.join(path)).unwrap(),
        "new changes"
    );
    assert!(source.join("docs/other.txt").exists());
    fs::write(source.join(path), "version one").unwrap();
    folder.delete_everywhere("docs", &expected).await.unwrap();
    assert_eq!(archived(&source, path), ["version one"]);
    assert_eq!(archived(&target, path), ["version one"]);
    assert!(!source.join(path).exists() && !target.join(path).exists());
    assert!(other.join(path).exists());
    offline.sync(&code, false, false).await.unwrap();
    assert!(!other.join(path).exists());
    assert!(archived(&other, path).is_empty());
    fs::create_dir_all(source.join("docs/sub")).unwrap();
    fs::write(source.join(path), "version two").unwrap();
    folder.sync(&code, true, false).await.unwrap();
    let expected = folder
        .index()
        .unwrap()
        .unwrap()
        .files
        .into_iter()
        .map(|e| (e.path, e.content_hash))
        .collect();
    share.set_backup_deleted(false).unwrap();
    share.delete_everywhere(path, &expected).await.unwrap();
    folder.sync(&code, true, false).await.unwrap();
    assert_eq!(archived(&source, path), ["version one"]);
    assert_eq!(archived(&target, path).len(), 2);
    node.stop().await.unwrap();
}

#[tokio::test]
async fn image_index_reports_progress_and_renders_the_selected_quality() {
    use rustsync::{IndexQuality, StorageOptions};
    use std::time::Duration;
    let temp = tempdir().unwrap();
    let source = temp.path().join("photos");
    fs::create_dir(&source).unwrap();
    let image = image::RgbImage::from_pixel(600, 300, image::Rgb([150, 35, 10]));
    image.save(source.join("test.png")).unwrap();
    fs::copy(source.join("test.png"), source.join("another.png")).unwrap();
    let owner = Receiver::open(&temp.path().join("owner")).unwrap();
    let share = owner.host_folder(&source).await.unwrap();
    let directory = source.canonicalize().unwrap();
    let options: StorageOptions = serde_json::from_str(r#"{"thumbnails":true}"#).unwrap();
    assert_eq!(options.quality, IndexQuality::Standard);
    for (quality, edge) in [
        (IndexQuality::Compact, 128),
        (IndexQuality::Standard, 256),
        (IndexQuality::High, 512),
    ] {
        share
            .set_storage_options(StorageOptions { quality, ..options })
            .unwrap();
        let progress = || {
            owner
                .transfer_status()
                .index_tasks
                .into_iter()
                .find(|t| t.directory == directory && t.phase == "生成图片索引")
        };
        let mut seen = false;
        let refresh = share.refresh(false);
        tokio::pin!(refresh);
        loop {
            tokio::select! {
                result = &mut refresh => {result.unwrap(); break;}
                _ = tokio::time::sleep(Duration::from_millis(2)) => {
                    if let Some(task) = progress() {
                        seen = true;
                        assert_eq!(task.total,2);
                        assert!(task.done <= task.total);
                        assert_eq!(share.info().await.unwrap().files, 2);
                    }
                }
            }
        }
        assert!(seen);
        assert!(progress().is_none());
        let jpeg = share.offline_preview("test.png").unwrap();
        assert_eq!(image::load_from_memory(&jpeg).unwrap().width(), edge);
        assert_eq!(share.storage_options().unwrap().quality, quality);
    }
}
