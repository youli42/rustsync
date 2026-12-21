use rustsync::{FolderReplica, Receiver, ShareCodeKind, StorageOptions, blocks};
use std::{collections::BTreeMap, fs, path::Path};

// Include discovery and Windows endpoint startup under parallel test load,
// but require success before a single unreachable QUIC dial times out (15s).
const JOIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(14);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn original_permanent_code_discovers_a_later_member_on_lan() -> anyhow::Result<()> {
    discover_later_member(ShareCodeKind::Permanent).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn temporary_code_is_reusable_after_the_issuer_disconnects() -> anyhow::Result<()> {
    discover_later_member(ShareCodeKind::Temporary).await
}

async fn discover_later_member(kind: ShareCodeKind) -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(tmp.path(), "a");
    let (b, fb) = device(tmp.path(), "b");
    let (c, fc) = device(tmp.path(), "c");
    let an = a.start_peer(addr).await?;
    let bn = b.start_peer(addr).await?;
    let _cn = c.start_peer(addr).await?;
    let pairing = fa.create_repository().await?;
    let sa = fa.serve();
    // The invitation predates B. C has neither B's address nor its identity.
    let original = fa.share_code(kind).await?;
    fb.join_repository(&original).await?;
    let sb = fb.serve();
    fs::write(fb.directory.join("from-b.txt"), b"from a later member")?;
    fb.sync(&pairing, true, false).await?;
    drop(sa);
    an.stop().await?;
    bn.stop().await?;
    let _new_port = b.start_peer(addr).await?;
    let (d, fd) = device(tmp.path(), "d");
    let _dn = d.start_peer(addr).await?;
    let (joined, other) = tokio::time::timeout(JOIN_DEADLINE, async {
        tokio::try_join!(fc.join_repository(&original), fd.join_repository(&original))
    })
    .await??;
    assert_eq!(other, pairing);
    assert_eq!(joined, pairing);
    assert_eq!(fc.index()?.unwrap().files[0].path, "from-b.txt");
    let _sc = fc.serve();
    fc.sync(&pairing, true, false).await?;
    assert_eq!(
        fs::read(fc.directory.join("from-b.txt"))?,
        b"from a later member"
    );
    drop(sb);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn isolated_member_finds_a_peer_that_joined_while_it_was_away() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(tmp.path(), "a");
    let (b, fb) = device(tmp.path(), "b");
    let (c, fc) = device(tmp.path(), "c");
    let an = a.start_peer(addr).await?;
    let bn = b.start_peer(addr).await?;
    let _cn = c.start_peer(addr).await?;
    fa.create_repository().await?;
    let sa = fa.serve();
    let code = fa.share_code(ShareCodeKind::Permanent).await?;
    fb.join_repository(&code).await?;
    bn.stop().await?;
    drop((fb, b));
    fc.join_repository(&code).await?;
    let _sc = fc.serve();
    drop(sa);
    an.stop().await?;

    // B only knows A. Resume the existing folder with no invitation.
    let (b, fb) = device(tmp.path(), "b");
    // Enable the same direct-session tracking as the desktop app.
    b.set_device_name("Returning B".into());
    let _bn = b.start_peer(addr).await?;
    let mut connections = b.direct_peers();
    let _sb = fb.serve();
    let c_id = c.device_id()?;
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        connections.wait_for(|peers| peers.contains_key(&c_id)),
    )
    .await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permanent_code_joins_through_either_surviving_member() -> anyhow::Result<()> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(root, "a");
    let (b, fb) = device(root, "b");
    let (c, fc) = device(root, "c");
    let (d, fd) = device(root, "d");
    let (_e, fe) = device(root, "e");
    let an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    let _cn = c.start_peer(addr).await?;
    let _dn = d.start_peer(addr).await?;
    fs::write(fa.directory.join("shared.txt"), "any member")?;
    let pairing = fa.create_repository().await?;
    let sa = fa.serve();
    for folder in [&fb, &fc] {
        folder
            .sync(&fa.share_code(ShareCodeKind::Temporary).await?, true, false)
            .await?;
        assert_eq!(
            fs::read(folder.directory.join("shared.txt"))?,
            b"any member"
        );
    }
    let sb = fb.serve();
    let sc = fc.serve();
    let permanent = fa.share_code(ShareCodeKind::Permanent).await?;
    let decode = |code: &str| -> anyhow::Result<serde_json::Value> {
        let compressed = URL_SAFE_NO_PAD.decode(&code[4..])?;
        Ok(serde_json::from_reader(flate2::read::ZlibDecoder::new(
            compressed.as_slice(),
        ))?)
    };
    let payload = decode(&permanent)?;
    assert_eq!(payload["members"].as_array().unwrap().len(), 2);
    let from_b = decode(&fb.share_code(ShareCodeKind::Permanent).await?)?;
    assert_eq!(payload["token"], from_b["token"]);
    let temporary = decode(&fa.share_code(ShareCodeKind::Temporary).await?)?;
    assert_eq!(temporary["members"].as_array().unwrap().len(), 2);
    assert!(temporary.get("temporary").is_some() && temporary.get("permanent").is_none());
    assert_ne!(
        temporary["token"],
        decode(&fa.share_code(ShareCodeKind::Temporary).await?)?["token"]
    );
    for field in [
        "issued_at",
        "nonce",
        "token",
        "members",
        "mode",
        "permanent",
    ] {
        let mut forged = temporary.clone();
        match field {
            "issued_at" => forged["temporary"]["window"][field] = serde_json::json!(1),
            "nonce" => {
                forged["temporary"]["window"][field][0] = serde_json::json!(
                    temporary["temporary"]["window"][field][0].as_u64().unwrap() ^ 1
                )
            }
            "members" => forged[field] = serde_json::json!([]),
            "mode" => forged[field] = serde_json::json!("selective"),
            _ => forged[field] = payload[field].clone(),
        }
        let code = format!(
            "RS3-{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged)?)
        );
        assert!(Receiver::repository_invitation_id(&code).is_err());
        assert!(fd.join_repository(&code).await.is_err());
        assert!(fd.repository_pairing()?.is_none());
    }
    assert_ne!(temporary["token"], payload["token"]);
    for field in ["token", "members", "mode"] {
        let mut forged = payload.clone();
        forged[field] = match field {
            "token" => temporary["token"].clone(),
            "members" => serde_json::json!([]),
            _ => serde_json::json!("selective"),
        };
        let code = format!(
            "RS3-{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged)?)
        );
        assert!(Receiver::repository_invitation_id(&code).is_err());
        assert!(fd.join_repository(&code).await.is_err());
        assert!(fd.repository_pairing()?.is_none());
    }
    // A is offline and B is reachable but has paused this share. C alone
    // must be enough for both the initial index and the file body.
    drop((sa, sb));
    an.stop().await?;
    let join = tokio::time::timeout(JOIN_DEADLINE, fd.join_repository(&permanent)).await??;
    assert_eq!(join, pairing);
    assert_eq!(fd.index()?.unwrap().files[0].path, "shared.txt");
    fd.sync(&pairing, true, false).await?;
    assert_eq!(fs::read(fd.directory.join("shared.txt"))?, b"any member");
    // Reuse the exact same invitation with B as the only active member.
    drop(sc);
    let _sb = fb.serve();
    assert_eq!(
        tokio::time::timeout(JOIN_DEADLINE, fe.join_repository(&permanent)).await??,
        pairing
    );
    assert_eq!(fe.index()?.unwrap().files[0].path, "shared.txt");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_on_a_different_peer_after_receiver_restart() -> anyhow::Result<()> {
    use std::time::Duration;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(root, "a");
    let (b, fb) = device(root, "b");
    let (c, fc) = device(root, "c");
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    let mut bytes = vec![0; 16 * 1024 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut bytes);
    fs::write(fa.directory.join("movie"), &bytes)?;
    fa.create_repository().await?;
    let sa = fa.serve();
    fb.sync(&fa.share_code(ShareCodeKind::Temporary).await?, true, false)
        .await?;
    let sb = fb.serve();
    fc.set_storage_options(StorageOptions {
        block_store: true,
        ..Default::default()
    })?;
    fc.set_sync_mode(rustsync::SyncMode::Selective)?;
    fc.join_repository(&fb.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    drop(sa);
    let file = fc.directory.join(".RustSync/blocks.sqlite3");
    let job = tokio::spawn(async move { fc.download("movie").await });
    tokio::time::timeout(Duration::from_secs(40), async {
        while c.transfer_status().received_bytes < 1024 * 1024 {
            assert!(!job.is_finished(), "download ended before interruption");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await?;
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
    drop((sb, c));
    let _again = fa.serve();
    let db = rusqlite::Connection::open(&file)?;
    let saved: i64 = db.query_row(
        "SELECT coalesce(sum(length(data)),0) FROM incoming",
        [],
        |row| row.get(0),
    )?;
    assert!(saved > 0 && saved < bytes.len() as i64);
    let (restarted, folder) = device(root, "c");
    let received = folder.download("movie").await?;
    assert_eq!(received, restarted.transfer_status().received_bytes);
    assert_eq!(received + saved as u64, bytes.len() as u64);
    assert_eq!(fs::read(folder.directory.join("movie"))?, bytes);
    assert_eq!(
        db.query_row("SELECT count(*) FROM incoming", [], |r| r.get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn repository_entry_points_reject_old_codes_and_unrelated_device_keys() -> anyhow::Result<()>
{
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let a = Receiver::open_device(&root.join("device-a"))?;
    let b = Receiver::open_device(&root.join("device-b"))?;
    let _listener = a.start_peer("127.0.0.1:0".parse()?).await?;
    let src = root.join("src");
    let dst = root.join("dst");
    fs::create_dir(&src)?;
    fs::create_dir(&dst)?;
    let folder = FolderReplica::open(&a, &src)?;
    let pairing = folder.create_repository().await?;
    let _reg = folder.serve();
    let code = folder.share_code(ShareCodeKind::Temporary).await?;
    assert!(code.starts_with("RS3-"));
    let target = FolderReplica::open(&b, &dst)?;
    assert!(
        target
            .join_repository(&code.replacen("RS3-", "RS1-", 1))
            .await
            .is_err()
    );
    assert!(target.join_repository(&pairing).await.is_err());
    assert!(target.repository_pairing()?.is_none());
    assert!(FolderReplica::open(&b, &src)?.repository_pairing().is_err());
    assert_eq!(target.join_repository(&code).await?, pairing);
    assert_eq!(target.repository_pairing()?, Some(pairing));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forget_offline_peer_until_authenticated_return() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(tmp.path(), "a");
    let (b, fb) = device(tmp.path(), "b");
    let _an = a.start_peer(addr).await?;
    let bn = b.start_peer(addr).await?;
    let pairing = fa.create_repository().await?;
    let _sa = fa.serve();
    fb.join_repository(&fa.share_code(ShareCodeKind::Permanent).await?)
        .await?;
    let sb = fb.serve();
    let id = b.device_id()?;
    fs::write(fb.directory.join("keep.txt"), b"data")?;
    fb.sync(&pairing, true, false).await?;
    fa.sync(&pairing, true, false).await?;
    assert!(fa.index()?.unwrap().peers.contains(&id));
    assert!(fa.forget_peer(&a.device_id()?).is_err());
    assert!(fa.forget_peer("unknown").is_err());
    let connected = || a.network_status().routes.iter().any(|r| r.peer == id);
    tokio::time::timeout(JOIN_DEADLINE, async {
        while !connected() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await?;
    assert!(fa.forget_peer(&id).is_err());
    drop(sb);
    bn.stop().await?;
    drop((fb, b));
    tokio::time::timeout(JOIN_DEADLINE, async {
        while connected()
            || a.shared_connections()
                .borrow()
                .iter()
                .any(|e| e.first == id || e.second == id)
        {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await?;
    fa.forget_peer(&id)?;
    let index = fa.index()?.unwrap();
    assert!(index.forgotten.contains(&id));
    assert!(!index.peers.contains(&id) && !index.inventory_times.contains_key(&id));
    assert!(index.files.iter().all(|f| !f.holders.contains(&id)));
    assert_eq!(fs::read(fa.directory.join("keep.txt"))?, b"data");
    let (b, fb) = device(tmp.path(), "b");
    let _bn = b.start_peer(addr).await?;
    let _sb = fb.serve();
    fb.sync(&pairing, true, false).await?;
    let index = fa.index()?.unwrap();
    assert!(!index.forgotten.contains(&id));
    assert!(index.peers.contains(&id));
    Ok(())
}

fn device(root: &Path, name: &str) -> (Receiver, FolderReplica) {
    let device = Receiver::open(&root.join(name)).unwrap();
    let path = root.join(format!("{name}-files"));
    fs::create_dir_all(&path).unwrap();
    let folder = FolderReplica::open(&device, &path).unwrap();
    (device, folder)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn history_stays_local_and_rejoining_first_peer_accepts_restore_and_deletion()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(root, "a");
    let (b, fb) = device(root, "b");
    let (c, fc) = device(root, "c");
    let first = a.start_peer(addr).await?;
    let old = first.bound();
    let _bn = b.start_peer(addr).await?;
    let _cn = c.start_peer(addr).await?;
    fs::write(fa.directory.join("doc"), "v1")?;
    fs::write(fa.directory.join("obsolete"), "old")?;
    let pairing = fa.create_repository().await?;
    let sa = fa.serve();
    fb.set_storage_options(StorageOptions {
        block_store: true,
        history_limit: 4,
        history_days: 30,
        ..Default::default()
    })?;
    fb.sync(&fa.share_code(ShareCodeKind::Temporary).await?, true, false)
        .await?;
    let _sb = fb.serve();
    fc.sync(&fb.share_code(ShareCodeKind::Temporary).await?, true, false)
        .await?;
    let _sc = fc.serve();
    fs::write(fc.directory.join("doc"), "v2")?;
    fc.sync(&pairing, true, true).await?;
    fb.sync(&pairing, true, true).await?;
    fa.sync(&pairing, true, true).await?;
    assert_eq!(fs::read(fa.directory.join("doc"))?, b"v2");
    drop(sa);
    first.stop().await?;
    fs::write(fc.directory.join("doc"), "v3")?;
    fc.sync(&pairing, true, true).await?;
    fb.sync(&pairing, true, true).await?;
    assert_eq!(fs::read(fb.directory.join("doc"))?, b"v3");
    let page = blocks::history_page(&fb.directory, None)?;
    assert_eq!(page.history_count, 2);
    let original = page
        .versions
        .iter()
        .find(|v| v.hash == blake3::hash(b"v1").to_hex().as_str())
        .unwrap();
    blocks::restore(&fb.directory, original.id)?;
    fb.sync(&pairing, true, true).await?;
    fb.delete_everywhere(
        "obsolete",
        &BTreeMap::from([("obsolete".into(), blake3::hash(b"old").to_hex().to_string())]),
    )
    .await?;
    fc.sync(&pairing, true, true).await?;
    assert_eq!(fs::read(fc.directory.join("doc"))?, b"v1");
    assert_eq!(blocks::inspect(&fc.directory)?.history_count, 0);
    let _an = a.start_peer(old).await?;
    let _sa = fa.serve();
    fa.sync(&pairing, true, true).await?;
    fc.sync(&pairing, true, true).await?;
    for folder in [&fa, &fb, &fc] {
        assert_eq!(fs::read(folder.directory.join("doc"))?, b"v1");
        assert!(!folder.directory.join("obsolete").exists());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unavailable_file_does_not_block_other_members_files() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(root, "a");
    let (b, fb) = device(root, "b");
    let (_c, fc) = device(root, "c");
    let node = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    fs::write(fa.directory.join("a-offline"), "only on a")?;
    let pairing = fa.create_repository().await?;
    let served = fa.serve();
    fb.set_sync_mode(rustsync::SyncMode::Selective)?;
    fb.join_repository(&fa.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    drop(served);
    node.stop().await?;
    let _bs = fb.serve();
    fs::write(fb.directory.join("z-available"), "from b")?;
    fb.sync(&pairing, true, false).await?;
    fc.join_repository(&fb.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    let result = fc.sync(&pairing, true, false).await;
    assert!(
        result
            .err()
            .is_some_and(|error| error.to_string().contains("1 个文件等待重试"))
    );
    assert_eq!(fs::read(fc.directory.join("z-available"))?, b"from b");
    assert!(!fc.directory.join("a-offline").exists());
    assert_eq!(fc.create_repository().await?, pairing);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn independent_members_survive_loss_of_first_device() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(root, "a");
    let (b, fb) = device(root, "b");
    let (c, fc) = device(root, "c");
    let (d, fd) = device(root, "d");
    let node = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    let _cn = c.start_peer(addr).await?;
    let _dn = d.start_peer(addr).await?;
    fs::write(fa.directory.join("one"), "first")?;
    fs::write(fa.directory.join("remove"), "old")?;
    let pairing = fa.create_repository().await?;
    assert!(
        pairing.starts_with("rs3-") && !pairing.contains(&a.device_id()?) && !pairing.contains('@')
    );
    let served = fa.serve();
    let invite = fa.share_code(ShareCodeKind::Permanent).await?;
    assert!(fd.join_directory(&pairing).await.is_err());
    fb.set_storage_options(StorageOptions {
        block_store: true,
        history_limit: 2,
        ..Default::default()
    })?;
    fb.sync(&invite, true, false).await?;
    let _bs = fb.serve();
    fc.sync(&invite, true, false).await?;
    let _cs = fc.serve();
    assert_eq!(fs::read(fb.directory.join("one"))?, b"first");
    assert_eq!(fs::read(fc.directory.join("one"))?, b"first");
    drop(served);
    node.stop().await?;
    drop((a, fa));
    fs::remove_dir_all(root.join("a"))?;
    fs::remove_dir_all(root.join("a-files"))?;

    fs::write(fb.directory.join("one"), "second")?;
    fb.sync(&pairing, true, true).await?;
    assert!(
        blocks::inspect(&fb.directory)?
            .versions
            .iter()
            .any(|v| v.path == "one" && !v.current)
    );
    fb.rename("one", "renamed").await?;
    fb.delete_everywhere(
        "remove",
        &BTreeMap::from([("remove".into(), blake3::hash(b"old").to_hex().to_string())]),
    )
    .await?;
    let invite = fb.share_code(ShareCodeKind::Temporary).await?;
    fd.sync(&invite, true, false).await?;
    let _ds = fd.serve();
    assert_eq!(fd.index()?.unwrap().peer, pairing);
    assert_eq!(fs::read(fd.directory.join("renamed"))?, b"second");
    let (_e, fe) = device(root, "e");
    assert_eq!(fe.join_repository(&invite).await?, pairing);
    fs::write(fd.directory.join("new"), "via D")?;
    fd.sync(&pairing, true, true).await?;
    fb.sync(&pairing, true, true).await?;
    fc.sync(&pairing, true, true).await?;
    for folder in [&fb, &fc, &fd] {
        assert_eq!(fs::read(folder.directory.join("renamed"))?, b"second");
        assert_eq!(fs::read(folder.directory.join("new"))?, b"via D");
        assert!(!folder.directory.join("one").exists());
        assert!(!folder.directory.join("remove").exists());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writes_preserve_conflict_and_last_copy() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(root, "a");
    let (b, fb) = device(root, "b");
    let an = a.start_peer(addr).await?;
    let bn = b.start_peer(addr).await?;
    let path = fa.directory.join("doc");
    let other = fb.directory.join("doc");
    fs::write(&path, "original")?;
    let pairing = fa.create_repository().await?;
    assert!(fa.release("doc").await.is_err());
    let sa = fa.serve();
    let invite = fa.share_code(ShareCodeKind::Temporary).await?;
    fb.sync(&invite, true, false).await?;
    let sb = fb.serve();
    fs::write(&path, "from A")?;
    fs::write(&other, "from B")?;
    fa.sync(&pairing, true, true).await?;
    fb.sync(&pairing, true, true).await?;
    fa.sync(&pairing, true, true).await?;
    let winner = fs::read(&path)?;
    let loser = if winner == b"from A" {
        b"from B"
    } else {
        b"from A"
    };
    assert_eq!(fs::read(&other)?, winner);
    let mut conflicts = Vec::new();
    for folder in [&fa, &fb] {
        let dir = folder.directory.join(".RustSync/conflicts");
        if dir.is_dir() {
            for slot in fs::read_dir(&dir)? {
                conflicts.push(fs::read(slot?.path().join("doc"))?);
            }
        }
    }
    assert!(conflicts.iter().any(|c| c == loser));
    let (ra, rb) = tokio::join!(fa.release("doc"), fb.release("doc"));
    assert!(ra.is_err() || rb.is_err());
    if path.exists() && other.exists() {
        fa.release("doc").await?;
    }
    let (remaining, released) = if path.exists() {
        (&fa, &fb)
    } else {
        (&fb, &fa)
    };
    assert!(remaining.release("doc").await.is_err());
    released.download("doc").await?;
    assert_eq!(fs::read(&other)?, winner);
    assert_eq!(fs::read(&path)?, winner);
    drop((sa, sb));
    an.stop().await?;
    bn.stop().await?;
    drop((a, fa, b, fb));
    let (b, fb) = device(root, "b");
    let _node = b.start_peer(addr).await?;
    let _sb = fb.serve();
    assert_eq!(fb.index()?.unwrap().peer, pairing);
    let (_c, fc) = device(root, "c");
    fc.sync(&fb.share_code(ShareCodeKind::Temporary).await?, true, false)
        .await?;
    assert_eq!(fs::read(fc.directory.join("doc"))?, winner);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_policy_changes_survive_cancellation_and_member_restart() -> anyhow::Result<()> {
    use rustsync::{Availability, SyncMode};
    let temp = tempfile::tempdir()?;
    let (a, owner) = device(temp.path(), "owner");
    let (b, member) = device(temp.path(), "member");
    let _node = a.start_peer("127.0.0.1:0".parse()?).await?;
    fs::create_dir(owner.directory.join("dir"))?;
    fs::write(owner.directory.join("dir/doc"), "first")?;
    fs::write(owner.directory.join("dir/other"), "unselected")?;
    let pairing = owner.create_repository().await?;
    let _registration = owner.serve();
    member.set_sync_mode(SyncMode::Selective)?;
    member
        .join_repository(&owner.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    let path = "dir/doc";
    member.pin_paths(vec![path.to_owned()])?;
    assert!(member.cancel_download(path, true));
    member.sync(&pairing, true, false).await?;
    assert!(!member.directory.join(path).exists());
    assert!(
        member
            .index()?
            .unwrap()
            .files
            .iter()
            .any(|f| f.path == path && f.pinned)
    );
    member.set_policy(path, Availability::Offline)?;
    member.download_for_user(path, false).await?;
    assert!(member.index()?.unwrap().files.iter().all(|f| !f.pinned));
    member.pin_paths(vec![path.to_owned()])?;
    drop((member, b));
    let (_device, reopened) = device(temp.path(), "member");
    fs::write(owner.directory.join(path), "new revision")?;
    owner.sync(&pairing, true, true).await?;
    reopened.sync(&pairing, true, true).await?;
    assert_eq!(fs::read(reopened.directory.join(path))?, b"new revision");
    assert!(!reopened.directory.join("dir/other").exists());
    assert!(
        reopened
            .index()?
            .unwrap()
            .files
            .iter()
            .any(|f| f.path == path && f.pinned && f.local)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn index_session_reuse_pause_and_offline_reporting() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(temp.path(), "a");
    let (b, fb) = device(temp.path(), "b");
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    let key = fa.create_repository().await?;
    let sa = fa.serve();
    fb.join_repository(&fa.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    let sb = fb.serve();
    let first = Box::pin(fb.sync(&key, true, false)).await?;
    assert_eq!(first.peers.succeeded, 1);
    let second = Box::pin(fb.sync(&key, true, false)).await?;
    assert_eq!(second.peers.reused, 1);
    assert!(second.peers.warning().is_none());
    drop(sb);
    let _registered = fb.serve();
    assert_eq!(Box::pin(fb.sync(&key, true, false)).await?.peers.reused, 0);
    drop(sa);
    fs::write(fb.directory.join("offline.txt"), b"pending")?;
    let cached = Box::pin(fb.sync(&key, true, false)).await?;
    assert_eq!(cached.peers.attempted, 1);
    assert_eq!(cached.peers.succeeded, 0);
    assert!(cached.peers.warning().is_some());
    assert_eq!(cached.files, 1);
    let mut backoff = rustsync::SyncBackoff::default();
    backoff.record(Some(&cached));
    assert!(!backoff.due());
    let _online = fa.serve();
    let recovered = Box::pin(fb.sync(&key, true, true)).await?;
    backoff.record(Some(&recovered));
    assert!(backoff.due());
    Box::pin(fa.sync(&key, true, true)).await?;
    assert_eq!(fs::read(fa.directory.join("offline.txt"))?, b"pending");
    Ok(())
}

#[tokio::test]
async fn quiet_tree_pulls_peer_changes_and_force_rediscovers_local_files() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let addr = "127.0.0.1:0".parse()?;
    let (a, fa) = device(temp.path(), "a");
    let (b, fb) = device(temp.path(), "b");
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    fb.join_repository(&fa.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    let _sb = fb.serve();
    fs::write(fa.directory.join("remote.txt"), b"remote")?;
    Box::pin(fa.sync(&key, true, true)).await?;

    // Simulate a lost notification. A quiet tick must still receive remote files.
    fs::write(fb.directory.join("missed.txt"), b"local")?;
    fs::create_dir(fb.directory.join("empty"))?;
    Box::pin(fb.sync_with_local_scan(&key, true, false, false)).await?;
    assert_eq!(fs::read(fb.directory.join("remote.txt"))?, b"remote");
    let before = fb.index_with_local_directories(false)?.unwrap();
    assert!(!before.files.iter().any(|file| file.path == "missed.txt"));
    assert!(!before.directories.iter().any(|dir| dir == "empty"));

    Box::pin(fb.sync_with_local_scan(&key, true, true, false)).await?;
    let after = fb.index_with_local_directories(false)?.unwrap();
    assert!(after.files.iter().any(|file| file.path == "missed.txt"));
    assert!(after.directories.iter().any(|dir| dir == "empty"));
    Ok(())
}
