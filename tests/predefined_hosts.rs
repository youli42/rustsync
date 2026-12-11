use std::{fs, net::SocketAddr};

use rustsync::Receiver;
use tempfile::tempdir;

#[tokio::test]
async fn resolves_predefined_hosts_on_the_publishers_port_and_reuses_them_for_downloads() {
    let root = tempdir().unwrap();
    let folder = root.path().join("shared");
    let receiver_dir = root.path().join("receiver");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("file.txt"), "shared contents").unwrap();
    let publisher = Receiver::open(&root.path().join("publisher")).unwrap();
    let receiver = Receiver::open(&receiver_dir).unwrap();
    let running = publisher
        .start_share(
            &folder,
            "127.0.0.1:0".parse().unwrap(),
            &[receiver.device_id().unwrap()],
        )
        .await
        .unwrap();

    // The IP in the original pairing is unavailable, but its port and identity are correct.
    let (id, address) = running.info().pairing.split_once('@').unwrap();
    let port = address.parse::<SocketAddr>().unwrap().port();
    let pairing = format!("{id}@127.0.0.2:{port}");
    let connection_details = format!("{pairing}\r\nLOCALHOST\r\nlocalhost");
    assert_eq!(receiver.sync(&connection_details).await.unwrap(), 1);
    let reopened = Receiver::open(&receiver_dir).unwrap();
    assert_eq!(
        reopened.index().unwrap().unwrap().predefined_hosts,
        ["localhost"]
    );
    assert_eq!(reopened.sync(&pairing).await.unwrap(), 1);
    let downloaded = reopened.get("file.txt").await.unwrap();
    assert_eq!(fs::read_to_string(downloaded).unwrap(), "shared contents");

    assert!(
        reopened
            .set_predefined_hosts(&pairing, &["127.0.0.1:80".into()])
            .is_err()
    );
    assert_eq!(
        reopened.index().unwrap().unwrap().predefined_hosts,
        ["localhost"]
    );
    assert_eq!(
        reopened
            .set_predefined_hosts(&pairing, &["127.0.0.1".into()])
            .unwrap(),
        ["127.0.0.1"]
    );
    assert_eq!(reopened.sync(&pairing).await.unwrap(), 1);
    reopened.set_predefined_hosts(&pairing, &[]).unwrap();
    assert!(
        reopened
            .index()
            .unwrap()
            .unwrap()
            .predefined_hosts
            .is_empty()
    );
    running.stop().await.unwrap();
}

#[tokio::test]
async fn published_host_settings_follow_the_folder_when_it_is_reopened() {
    let root = tempdir().unwrap();
    let first = root.path().join("first");
    let second = root.path().join("second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let publisher = Receiver::open(&root.path().join("publisher")).unwrap();
    let receiver = Receiver::open(&root.path().join("receiver")).unwrap();
    let allowed = [receiver.device_id().unwrap()];
    let bind = "127.0.0.1:0".parse().unwrap();

    let mut first_share = publisher.start_share(&first, bind, &allowed).await.unwrap();
    let hosts = first_share
        .set_predefined_hosts(&["Nas.Example".into(), "[::1]".into()])
        .unwrap();
    assert_eq!(hosts, ["nas.example", "::1"]);
    first_share.stop().await.unwrap();

    let second_share = publisher
        .start_share(&second, bind, &allowed)
        .await
        .unwrap();
    assert!(second_share.info().predefined_hosts.is_empty());
    second_share.stop().await.unwrap();

    let reopened = publisher.start_share(&first, bind, &allowed).await.unwrap();
    assert_eq!(reopened.info().predefined_hosts, hosts);
    reopened.stop().await.unwrap();
}
