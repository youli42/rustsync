use anyhow::Result;
use rustsync::{FolderReplica, Receiver, ShareCodeKind, StorageKind, blocks, snapshots};
use std::fs;

#[test]
fn missing_and_corrupt_snapshot_blocks_require_a_verified_source() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let [target, good, bad] = ["target", "good", "bad"].map(|s| temp.path().join(s));
    for root in [&target, &good, &bad] {
        fs::create_dir(root)?;
        fs::write(root.join("a"), b"first")?;
        fs::write(root.join("b"), b"second")?;
        snapshots::create(root)?;
    }
    let snap = snapshots::create(&target)?;
    let state = temp.path().join("unused-device");
    let audit = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_rustsync"))
            .arg("--state")
            .arg(&state)
            .arg("audit")
            .arg(&target)
            .output()
    };
    let healthy = audit()?;
    assert!(healthy.status.success());
    assert!(!state.exists());
    let addr = |root: &std::path::Path, bytes: &[u8]| {
        let hash = blake3::hash(bytes).to_string();
        root.join(".RustSync/blocks")
            .join(&hash[..2])
            .join(&hash[2..])
    };
    assert!(blocks::audit(&target)?.is_empty());
    fs::remove_file(addr(&target, b"first"))?;
    fs::write(addr(&target, b"second"), b"XXXXXX")?;
    fs::write(addr(&bad, b"first"), b"spoof")?;
    fs::write(addr(&bad, b"second"), b"spoof!")?;
    let missing = blocks::audit(&target)?;
    assert_eq!(missing.len(), 2);
    let broken = audit()?;
    assert!(!broken.status.success());
    let report: serde_json::Value = serde_json::from_slice(&broken.stdout)?;
    assert_eq!(report["blocks"].as_array().unwrap().len(), 2);
    assert!(!state.exists());
    assert!(missing.iter().all(|d| d.snapshots == 2));
    assert_eq!(
        blocks::repair_from(&target, &temp.path().join("offline"))?
            .remaining
            .len(),
        2
    );
    assert_eq!(blocks::repair_from(&target, &bad)?.repaired, 0);
    assert!(!addr(&target, b"first").exists());
    assert_eq!(fs::read(addr(&target, b"second"))?, b"XXXXXX");
    let result = blocks::repair_from(&target, &good)?;
    assert_eq!(result.repaired, 2);
    assert!(result.remaining.is_empty());
    assert_eq!(blocks::verify(&target)?.damaged, 0);
    let backup = target.join(snapshots::recover(&target, snap)?);
    assert_eq!(fs::read(backup.join("a"))?, b"first");
    assert_eq!(fs::read(backup.join("b"))?, b"second");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_source_repairs_pack_and_snapshot_without_working_copy() -> Result<()> {
    repair_shared_pack(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_peer_preserves_damaged_pack_and_references() -> Result<()> {
    repair_shared_pack(true).await
}

async fn repair_shared_pack(offline: bool) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let [src, dst] = ["src", "dst"].map(|n| tmp.path().join(n));
    fs::create_dir(&src)?;
    fs::create_dir(&dst)?;
    let [a, b] = ["a", "b"].map(|n| Receiver::open(&tmp.path().join(n)).unwrap());
    let node = a.start_peer("127.0.0.1:0".parse()?).await?;
    let data = vec![17u8; 96 * 1024];
    for name in ["one", "two"] {
        fs::write(src.join(name), &data)?;
    }
    let origin = a.host_folder(&src).await?;
    let code = origin.share_code(ShareCodeKind::Permanent).await?;
    let replica = FolderReplica::open(&b, &dst)?;
    replica.rebuild_storage(StorageKind::Blocks)?;
    let first = replica.sync(&code, true, true).await?;
    assert_eq!(first.downloaded_bytes, data.len() as u64);
    let snapshot = snapshots::create(&dst)?;
    assert!(blocks::audit(&dst)?.is_empty());
    let pack_dir = dst.join(".RustSync/block-packs-v1");
    let file = fs::read_dir(&pack_dir)?.next().unwrap()?.path();
    fs::write(&file, b"broken")?;
    let damage = blocks::audit(&dst)?;
    assert_eq!(damage.len(), 1);
    assert_eq!(damage[0].current, 2);
    assert_eq!(damage[0].snapshots, 1);
    let _serving = if offline {
        let bind = node.bound();
        node.stop().await?;
        let report = replica.repair_blocks().await?;
        assert_eq!(report.damaged_before, 1);
        assert_eq!(report.repaired, 0);
        assert!(!report.issues.is_empty());
        assert_eq!(report.remaining.len(), 1);
        assert_eq!(report.remaining[0].hash, damage[0].hash);
        assert_eq!(report.remaining[0].current, 2);
        assert_eq!(report.remaining[0].snapshots, 1);
        assert_eq!(fs::read(file)?, b"broken");
        a.start_peer(bind).await?
    } else {
        node
    };
    let report = replica.repair_blocks().await?;
    assert_eq!(report.repaired, 1, "{report:?}");
    assert!(report.issues.is_empty(), "{report:?}");
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(blocks::verify(&dst)?.damaged, 0);
    let restored = dst.join(snapshots::recover(&dst, snapshot)?);
    assert_eq!(fs::read(restored.join("one"))?, data);
    assert!(!dst.join("one").exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_repair_recovers_multiblock_boundaries_and_all_references() -> Result<()> {
    use rusqlite::OptionalExtension;
    use std::io::{Seek, SeekFrom, Write};
    let tmp = tempfile::tempdir()?;
    let [src, dst] = ["src", "dst"].map(|n| tmp.path().join(n));
    fs::create_dir(&src)?;
    fs::create_dir(&dst)?;
    let [a, b] = ["a", "b"].map(|n| Receiver::open(&tmp.path().join(n)).unwrap());
    let _node = a.start_peer("127.0.0.1:0".parse()?).await?;
    let mut data = vec![0; 2 * 1024 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut data);
    let hash = blake3::hash(&data).to_string();
    for name in ["one", "two"] {
        fs::write(src.join(name), &data)?;
    }
    let origin = a.host_folder(&src).await?;
    let code = origin.share_code(ShareCodeKind::Permanent).await?;
    let replica = FolderReplica::open(&b, &dst)?;
    replica.rebuild_storage(StorageKind::Blocks)?;
    replica.set_backup_deleted(true)?;
    replica.sync(&code, true, true).await?;
    let snapshot = snapshots::create(&dst)?;
    replica
        .delete_everywhere("two", &[("two".into(), hash.clone())].into())
        .await?;
    let trash = snapshots::list(&dst, true, None)?.items[0].id;
    let versions = blocks::inspect(&dst)?.versions;
    let history = versions
        .iter()
        .find(|v| !v.current && v.path == "two")
        .unwrap()
        .id;
    assert!(blocks::audit(&dst)?.is_empty());
    let state = dst.join(".RustSync");
    let db = rusqlite::Connection::open(state.join("blocks.sqlite3"))?;
    db.execute_batch("PRAGMA foreign_keys=OFF")?;
    let parts = db.prepare("SELECT p.hash FROM versions v JOIN parts p ON p.version=v.id WHERE v.current=1 AND v.path='one' ORDER BY p.seq")?
        .query_map([], |r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    assert!(parts.len() >= 8);
    let mid = parts.len() / 2;
    assert_eq!(
        db.execute("DELETE FROM blocks WHERE hash=?1", [&parts[0]])?,
        1
    );
    assert_eq!(
        db.execute("UPDATE blocks SET size=size-1 WHERE hash=?1", [&parts[mid]])?,
        1
    );
    for i in [0, mid, mid + 1] {
        let packed: Option<(String, u32)> = db
            .query_row(
                "SELECT name,offset FROM pack_index WHERE hash=?1",
                [&parts[i]],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (path, offset) = if let Some((name, offset)) = packed {
            (state.join("block-packs-v1").join(name), offset)
        } else {
            let h = &parts[i];
            let path = state.join("blocks").join(&h[..2]).join(&h[2..]);
            if i == mid + 1 {
                fs::remove_file(path)?;
                continue;
            }
            (path, 0)
        };
        let mut file = fs::OpenOptions::new().write(true).open(path)?;
        file.seek(SeekFrom::Start(offset.into()))?;
        file.write_all(b"damaged")?;
    }
    let damage = blocks::audit(&dst)?;
    assert_eq!(damage.len(), 3);
    for d in damage {
        assert_eq!((d.current, d.history, d.snapshots, d.trash), (1, 1, 1, 1));
    }
    let report = replica.repair_blocks().await?;
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(report.repaired, 3);
    assert!(report.issues.is_empty(), "{report:?}");
    // Older databases need not have a range index. Lose it and a boundary
    // together, then require recovery from the exact old manifest.
    db.execute("DELETE FROM range_index", [])?;
    assert_eq!(
        db.execute("DELETE FROM blocks WHERE hash=?1", [&parts[mid]])?,
        1
    );
    let report = replica.repair_blocks().await?;
    assert_eq!(report.repaired, 1, "{report:?}");
    assert!(report.remaining.is_empty(), "{report:?}");
    assert!(report.issues.is_empty(), "{report:?}");
    assert_eq!(blocks::verify(&dst)?.damaged, 0);
    for copy in [
        blocks::recover_copy(&dst, history)?,
        snapshots::recover(&dst, snapshot)?,
        snapshots::recover(&dst, trash)?,
    ] {
        assert_eq!(
            blake3::hash(&fs::read(dst.join(copy).join("two"))?).to_string(),
            hash
        );
    }
    assert_eq!(
        blake3::hash(&fs::read(blocks::export_version(
            &dst,
            "one",
            versions
                .iter()
                .find(|v| v.current && v.path == "one")
                .unwrap()
                .id,
            tmp.path()
        )?)?)
        .to_string(),
        hash
    );
    Ok(())
}
