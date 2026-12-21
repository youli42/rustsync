use super::*;
use crate::Receiver;
use tempfile::tempdir;
fn id(node: &Receiver) -> EndpointId {
    node.device_id().unwrap().parse().unwrap()
}
fn restrict(node: &Receiver, others: &[&Receiver]) {
    *node.direct_peers.allowed.write().unwrap() = Some(others.iter().map(|n| id(n)).collect());
}
async fn wait_route(node: &Receiver, share: ShareId, other: &Receiver) {
    let dest = id(other);
    timeout(Duration::from_secs(20), async {
        while node.direct_peers.presence.target(share, dest).is_none() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
}

// A route can still point through the departing publisher. Each relay also
// validates its path to the sender, so a one-way route cannot establish QUIC.
// A restarted node can learn routes before its mesh endpoint has been bound.
async fn wait_chain(share: ShareId, nodes: [&Receiver; 4]) {
    let endpoints = nodes.map(id);
    let ids = endpoints.map(|id| id.to_string());
    let scope = presence::share_label(share);
    until(|| {
        nodes.iter().enumerate().all(|(i, node)| {
            let status = node.network_status();
            if (i == 0 || i == 3)
                && node
                    .direct_peers
                    .presence
                    .target(share, endpoints[3 - i])
                    .is_none()
            {
                return false;
            }
            let matches = |dest: usize| {
                status.routes.iter().any(|route| {
                    route.share == scope
                        && route.peer == ids[dest]
                        && if dest < i {
                            route.path.iter().eq(ids[dest..i].iter().rev())
                        } else {
                            route.path == ids[i + 1..=dest]
                        }
                })
            };
            (i == 0 || matches(0)) && (i == 3 || matches(3))
        })
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_creator_chain() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let folder = root.join("files");
    fs::create_dir(&folder).unwrap();
    let bytes = vec![42; 512 * 1024];
    fs::write(folder.join("body"), &bytes).unwrap();
    let [owner, a, b, c, d] =
        ["owner", "a", "b", "c", "d"].map(|s| Receiver::open(&root.join(s)).unwrap());
    let bind = "127.0.0.1:0".parse().unwrap();
    let origin = owner.create_share(&folder, bind).await.unwrap();
    let code = origin.share_code(ShareCodeKind::Permanent).await.unwrap();
    let pairing = origin.info().pairing.clone();
    let share = *blake3::Hash::from_hex(&origin.info().share_id)
        .unwrap()
        .as_bytes();
    let mut nodes = vec![];
    for node in [&d, &c, &b, &a] {
        restrict(node, &[&owner]);
        nodes.push(node.start_peer(bind).await.unwrap());
        node.sync(&code).await.unwrap();
    }
    assert_eq!(fs::read(d.get("body").await.unwrap()).unwrap(), bytes);
    fs::write(folder.join("latest"), b"new revision").unwrap();
    assert_eq!(d.sync(&pairing).await.unwrap(), 2);
    origin.stop().await.unwrap();
    restrict(&a, &[&b]);
    restrict(&b, &[&a, &c]);
    restrict(&c, &[&b, &d]);
    restrict(&d, &[&c]);
    wait_chain(share, [&a, &b, &c, &d]).await;
    assert!(a.direct_peers.presence.target([77; 32], id(&d)).is_none());
    assert_eq!(a.sync(&pairing).await.unwrap(), 2);
    let (peer, replica) = Catalog::open(&a.state)
        .unwrap()
        .replica_owner()
        .unwrap()
        .unwrap();
    let copies = a
        .replica_client(peer, replica)
        .unwrap()
        .inventory(&[], &[])
        .await
        .unwrap();
    assert!(copies.copies[&d.device_id().unwrap()].contains_key("body"));
    assert!(copies.copies[&b.device_id().unwrap()].is_empty());
    assert!(copies.copies[&c.device_id().unwrap()].is_empty());
    // Try to select another share over an otherwise working authorized circuit.
    let (mesh, addr) = a.direct_peers.presence.target(share, id(&d)).unwrap();
    let conn = mesh.connect(addr, presence::mesh::ALPN).await.unwrap();
    assert!(
        request(&conn, Request::Select { share: [77; 32] })
            .await
            .is_err()
    );
    assert_eq!(
        path(&a, &d),
        vec![
            b.device_id().unwrap(),
            c.device_id().unwrap(),
            d.device_id().unwrap()
        ]
    );
    assert_eq!(fs::read(a.get("body").await.unwrap()).unwrap(), bytes);
    for node in [&b, &c] {
        assert!(
            node.state
                .join("cache")
                .read_dir()
                .into_iter()
                .flatten()
                .next()
                .is_none()
        );
    }
    // A fresh CLI process must be able to join via B without the creator.
    nodes.pop().unwrap().stop().await.unwrap();
    a.release("body").unwrap();
    let cli = Receiver::open(&a.state).unwrap();
    restrict(&cli, &[&b]);
    let session = cli.join_saved_network().await.unwrap().unwrap();
    wait_chain(share, [&cli, &b, &c, &d]).await;
    assert_eq!(fs::read(cli.get("body").await.unwrap()).unwrap(), bytes);
    session.stop().await.unwrap();
    assert_eq!(fs::read(b.get("body").await.unwrap()).unwrap(), bytes);
    for node in nodes {
        node.stop().await.unwrap();
    }
}

#[track_caller]
fn until(mut condition: impl FnMut() -> bool) -> impl Future<Output = ()> {
    let caller = std::panic::Location::caller();
    async move {
        timeout(Duration::from_secs(24), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("condition timed out at {caller}"));
    }
}
fn path(src: &Receiver, dest: &Receiver) -> Vec<String> {
    src.network_status()
        .routes
        .into_iter()
        .find(|r| r.peer == dest.device_id().unwrap())
        .map(|r| r.path)
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failover_partition_resume_and_upgrade() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let folder = root.join("files");
    fs::create_dir(&folder).unwrap();
    let bytes = vec![91; 2 * 1024 * 1024];
    fs::write(folder.join("payload"), &bytes).unwrap();
    let [a, b, c, d] = ["a", "b", "c", "d"].map(|s| Receiver::open(&root.join(s)).unwrap());
    let bind = "127.0.0.1:0".parse().unwrap();
    let origin = d.create_share(&folder, bind).await.unwrap();
    let code = origin.share_code(ShareCodeKind::Permanent).await.unwrap();
    let bn = b.start_peer(bind).await.unwrap();
    let cn = c.start_peer(bind).await.unwrap();
    for n in [&b, &c] {
        n.configure_relay(true, 256);
        restrict(n, &[&d, &a]);
        n.sync(&code).await.unwrap();
    }
    c.configure_relay(false, 256);
    a.sync(&code).await.unwrap();
    restrict(&a, &[&b, &c]);
    restrict(&d, &[&b, &c]);
    let share = *blake3::Hash::from_hex(&origin.info().share_id)
        .unwrap()
        .as_bytes();
    // Hold A's endpoint back while the control plane learns both paths.
    let peers = &a.direct_peers;
    peers
        .defer_mesh
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let an = a.start_peer(bind).await.unwrap();
    let [aid, bid, cid, did] = [&a, &b, &c, &d].map(|n| n.device_id().unwrap());
    until(|| {
        path(&a, &d) == [&bid, &did].map(String::as_str)
            && path(&d, &a) == [&bid, &aid].map(String::as_str)
            && path(&a, &c) == [cid.as_str()]
            && path(&d, &c) == [cid.as_str()]
            && [&b, &c]
                .iter()
                .all(|relay| path(relay, &a) == [aid.as_str()] && path(relay, &d) == [did.as_str()])
    })
    .await;
    wait_route(&d, share, &a).await;
    {
        let endpoint = peers.listener.read().unwrap().clone().unwrap();
        let mut dial = std::pin::pin!(routed_dial(
            &endpoint,
            origin.running.peer,
            &[],
            peers,
            Some(share)
        ));
        // Poll once with direct access blocked. An immediate error used to
        // discard the viable route before the mesh endpoint was bound.
        tokio::select! {
            biased;
            result = &mut dial => panic!("dial ended before binding: {:?}", result.err()),
            _ = std::future::ready(()) => {}
        }
        peers
            .defer_mesh
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(dial.await.unwrap().alpn(), presence::mesh::ALPN);
    }
    let download = |a: &Receiver| {
        let client = a.clone();
        tokio::spawn(async move { client.get_with_stats("payload").await })
    };
    let mut job = download(&a);
    tokio::select! {
        result = &mut job => panic!("initial transfer exited: {result:?}"),
        _ = until(|| a.transfer_status().received_bytes > 65536) => {}
    }
    c.configure_relay(true, 256);
    bn.stop().await.unwrap();
    until(|| {
        path(&a, &d).first() == Some(&c.device_id().unwrap())
            && c.network_status().forwarded > 65536
    })
    .await;
    assert!(b.network_status().forwarded > 65536);
    c.configure_relay(false, 0);
    until(|| path(&a, &d).is_empty()).await;
    assert!(
        timeout(Duration::from_secs(24), job)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    let partial = a.transfer_status().received_bytes;
    assert!(partial > 0 && partial < bytes.len() as u64);
    c.configure_relay(true, 128);
    until(|| path(&a, &d).len() == 2 && path(&d, &a).len() == 2).await;
    let mut job = download(&a);
    tokio::select! {
        result = &mut job => panic!("resumed transfer exited: {result:?}"),
        _ = until(|| a.transfer_status().received_bytes > partial + 16384) => {}
    }
    restrict(&a, &[&c, &d]);
    restrict(&d, &[&a, &c]);
    until(|| path(&a, &d).len() == 1 && path(&d, &a).len() == 1).await;
    let (file, received) = timeout(Duration::from_secs(20), job)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(received + partial, bytes.len() as u64);
    assert_eq!(fs::read(file).unwrap(), bytes);
    an.stop().await.unwrap();
    cn.stop().await.unwrap();
    origin.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn desktop_relay_serves_folder_rpcs_and_cancel() {
    use crate::FolderReplica;

    let root = tempdir().unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|s| Receiver::open(&root.path().join(s)).unwrap());
    let [target, relay, source, private] = ["target", "relay", "source", "private"].map(|s| {
        let dir = root.path().join(s);
        fs::create_dir(&dir).unwrap();
        dir
    });
    let payload = vec![7; 384 * 1024];
    fs::write(source.join("body"), &payload).unwrap();
    fs::write(private.join("secret"), b"separate").unwrap();
    let bind = "127.0.0.1:0".parse().unwrap();
    let mut nodes = vec![];
    for node in [&a, &b, &c] {
        node.set_device_name(node.device_id().unwrap());
        nodes.push(node.start_peer(bind).await.unwrap());
    }
    let origin = c.host_folder(&source).await.unwrap();
    let second = c.host_folder(&private).await.unwrap();
    let code = origin.share_code(ShareCodeKind::Permanent).await.unwrap();
    let middle = FolderReplica::open(&b, &relay).unwrap();
    let dest = FolderReplica::open(&a, &target).unwrap();
    for folder in [&middle, &dest] {
        folder.set_sync_mode(SyncMode::Selective).unwrap();
        folder.sync(&code, true, true).await.unwrap();
    }
    let pairing = dest.index().unwrap().unwrap().peer;
    restrict(&a, &[&b]);
    restrict(&c, &[&b]);
    let _b = middle.serve();
    let _a = dest.serve();
    let scope = *blake3::Hash::from_hex(origin.id()).unwrap().as_bytes();
    wait_route(&a, scope, &c).await;
    wait_route(&c, scope, &a).await;
    assert_eq!(
        path(&a, &c),
        vec![b.device_id().unwrap(), c.device_id().unwrap()]
    );
    let (ep, addr) = a.direct_peers.presence.target(scope, id(&c)).unwrap();
    let conn = ep.connect(addr, presence::mesh::ALPN).await.unwrap();
    let other = *blake3::Hash::from_hex(second.id()).unwrap().as_bytes();
    assert!(
        request(&conn, Request::Select { share: other })
            .await
            .is_err()
    );
    assert!(a.direct_peers.presence.target(other, id(&c)).is_none());

    b.configure_relay(true, 128);
    let mut running = std::pin::pin!(dest.download("body"));
    tokio::select! {
        result=&mut running=>panic!("unexpected completion {result:?}"),
        _=until(||a.transfer_status().received_bytes>16384)=>{}
    }
    assert!(dest.cancel_download("body", false));
    assert_eq!(
        timeout(Duration::from_secs(1), running)
            .await
            .unwrap()
            .unwrap_err()
            .to_string(),
        "下载已停止"
    );
    assert!(!target.join("body").exists());
    assert!(a.transfer_status().active.is_empty());
    b.configure_relay(true, 0);
    dest.download("body").await.unwrap();
    assert_eq!(fs::read(target.join("body")).unwrap(), payload);
    assert!(!relay.join("body").exists());
    fs::write(target.join("added"), b"upload").unwrap();
    dest.sync(&pairing, true, false).await.unwrap();
    assert_eq!(fs::read(source.join("added")).unwrap(), b"upload");
    dest.rename("added", "renamed").await.unwrap();
    assert!(source.join("renamed").is_file());
    assert!(b.network_status().forwarded > payload.len() as u64);
    drop(_b);
    until(|| path(&a, &c).is_empty() && path(&c, &a).is_empty()).await;
    for node in nodes {
        node.stop().await.unwrap();
    }
}
