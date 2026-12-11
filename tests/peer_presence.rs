use std::{fs, time::Duration};

use iroh::{
    Endpoint, EndpointAddr, RelayMode, SecretKey,
    endpoint::{Connection, presets},
};
use rustsync::{Receiver, ShareCodeKind};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

async fn open_index_connection(endpoint: &Endpoint, address: &EndpointAddr) -> Connection {
    let connection = endpoint
        .connect(address.clone(), b"rustsync/2")
        .await
        .unwrap();
    let (mut send, mut recv) = connection.open_bi().await.unwrap();
    send.write_u32(7).await.unwrap();
    send.write_all(br#""Index""#).await.unwrap();
    send.finish().unwrap();
    loop {
        let size = recv.read_u32().await.unwrap();
        if size == 0 {
            break;
        }
        let mut frame = vec![0; size as usize];
        recv.read_exact(&mut frame).await.unwrap();
    }
    connection
}

#[tokio::test]
async fn a_third_member_receives_connect_and_disconnect_for_the_same_share() {
    let root = tempdir().unwrap();
    let directory = root.path().join("shared");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("file.txt"), b"contents").unwrap();
    let a = Receiver::open(&root.path().join("a")).unwrap();
    let b_path = root.path().join("b");
    let b = Receiver::open(&b_path).unwrap();
    let c = Receiver::open(&root.path().join("c")).unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let origin = a.create_share(&directory, bind).await.unwrap();
    let c_node = c.start_peer(bind).await.unwrap();
    let code = origin.share_code(ShareCodeKind::Permanent).await.unwrap();
    b.sync(&code).await.unwrap();
    c.sync(&code).await.unwrap();

    let mut updates = c.shared_connection_events();
    let a_id = a.device_id().unwrap();
    let b_id = b.device_id().unwrap();
    let is_ab = |event: &rustsync::SharedConnectionEvent| {
        let edge = &event.connection;
        (edge.first == a_id && edge.second == b_id) || (edge.first == b_id && edge.second == a_id)
    };
    let identity = SecretKey::from_bytes(
        &fs::read(b_path.join("identity.key"))
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let endpoint = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .secret_key(identity)
        .bind()
        .await
        .unwrap();
    let address = EndpointAddr::new(a_id.parse().unwrap()).with_ip_addr(origin.info().listen_addr);
    let first = open_index_connection(&endpoint, &address).await;
    let connected = timeout(Duration::from_secs(5), async {
        loop {
            let event = updates.recv().await.unwrap();
            if is_ab(&event) && event.connected {
                break event.connection;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        connected.share,
        c.index().unwrap().unwrap().share_id.unwrap()
    );
    assert!(!c.direct_peers().borrow().contains_key(&b_id));

    let second = open_index_connection(&endpoint, &address).await;
    first.close(0u32.into(), b"first stream done");
    assert!(
        timeout(Duration::from_millis(250), async {
            loop {
                let event = updates.recv().await.unwrap();
                if is_ab(&event) && !event.connected {
                    break;
                }
            }
        })
        .await
        .is_err()
    );

    second.close(0u32.into(), b"last stream done");
    timeout(Duration::from_secs(5), async {
        loop {
            let event = updates.recv().await.unwrap();
            if event.connection == connected && !event.connected {
                break;
            }
        }
    })
    .await
    .unwrap();
    endpoint.close().await;
    c_node.stop().await.unwrap();
    origin.stop().await.unwrap();
}
