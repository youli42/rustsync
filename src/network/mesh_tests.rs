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
    d.sync(&pairing).await.unwrap();
    origin.stop().await.unwrap();
    restrict(&a, &[&b]);
    restrict(&b, &[&a, &c]);
    restrict(&c, &[&b, &d]);
    restrict(&d, &[&c]);
    wait_route(&a, share, &d).await;
    assert!(a.direct_peers.presence.target([77; 32], id(&d)).is_none());
    assert_eq!(a.sync(&pairing).await.unwrap(), 2);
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
    assert_eq!(fs::read(b.get("body").await.unwrap()).unwrap(), bytes);
    for node in nodes {
        node.stop().await.unwrap();
    }
}
