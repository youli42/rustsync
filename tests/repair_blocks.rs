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
    if offline {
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
        return Ok(());
    }
    let report = replica.repair_blocks().await?;
    assert!(report.remaining.is_empty(), "{report:?}");
    assert_eq!(blocks::verify(&dst)?.damaged, 0);
    let restored = dst.join(snapshots::recover(&dst, snapshot)?);
    assert_eq!(fs::read(restored.join("one"))?, data);
    assert!(!dst.join("one").exists());
    Ok(())
}
