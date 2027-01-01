use rustsync::{FolderReplica, Receiver, StorageKind, blocks};
use std::fs;

#[tokio::test]
async fn preflight_rejects_stale_heads_and_incomplete_scans_before_changing_layout()
-> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("repo");
    fs::create_dir(&dir)?;
    fs::write(dir.join("doc"), b"local")?;
    let device = Receiver::open_device(&tmp.path().join("device"))?;
    let folder = FolderReplica::open(&device, &dir)?;
    folder.initialize_files()?;
    folder.create_repository().await?;
    let original = folder.storage_layout()?;
    let db = rusqlite::Connection::open(dir.join(".RustSync/index.sqlite3"))?;
    db.execute(
        "INSERT INTO materialized_files(path,hash) VALUES('missing',?1)",
        [blake3::hash(b"missing").to_string()],
    )?;
    let error = folder.rebuild_storage(StorageKind::Blocks).unwrap_err();
    assert!(error.to_string().contains("missing"), "{error:#}");
    assert_eq!(folder.storage_layout()?, original);
    db.execute("DELETE FROM materialized_files WHERE path='missing'", [])?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join("doc"))?;
        let error = folder.rebuild_storage(StorageKind::Blocks).unwrap_err();
        assert!(error.to_string().contains("无法完整扫描"), "{error:#}");
        assert_eq!(folder.storage_layout()?, original);
    }
    assert_eq!(fs::read(dir.join("doc"))?, b"local");
    folder.rebuild_storage(StorageKind::Blocks)?;
    assert!(folder.storage_layout()?.ready(StorageKind::Blocks));
    Ok(())
}

#[tokio::test]
async fn conversion_keeps_a_cache_body_reserved_for_delta_transfer() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("repo");
    fs::create_dir(&dir)?;
    fs::write(dir.join("doc"), b"old")?;
    fs::write(dir.join("other"), b"new")?;
    let device = Receiver::open_device(&tmp.path().join("device"))?;
    let folder = FolderReplica::open(&device, &dir)?;
    folder.initialize_files()?;
    folder.create_repository().await?;
    let state = dir.join(".RustSync");
    let db = rusqlite::Connection::open(state.join("index.sqlite3"))?;
    let hash = blake3::hash(b"old").to_string();
    fs::create_dir_all(state.join("cache"))?;
    let cached = state.join("cache").join(&hash);
    fs::write(&cached, b"old")?;
    db.execute("INSERT INTO delta_bases VALUES ('other',?1)", [&hash])?;
    folder.rebuild_storage(StorageKind::Blocks)?;
    assert_eq!(fs::read(&cached)?, b"old");
    db.execute("DELETE FROM delta_bases WHERE path='other'", [])?;
    folder.rebuild_storage(StorageKind::Files)?;
    assert!(!cached.exists());
    assert_eq!(fs::read(dir.join("doc"))?, b"old");
    Ok(())
}

#[tokio::test]
async fn failed_rebuild_start_keeps_the_working_baseline_and_pending_deletes() -> anyhow::Result<()>
{
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("repo");
    fs::create_dir(&dir)?;
    fs::write(dir.join("doc"), b"local")?;
    let device = Receiver::open_device(&tmp.path().join("device"))?;
    let folder = FolderReplica::open(&device, &dir)?;
    folder.initialize_files()?;
    folder.create_repository().await?;
    let db = rusqlite::Connection::open(dir.join(".RustSync/index.sqlite3"))?;
    let baseline = || {
        db.query_row("SELECT payload FROM working_copy WHERE id=1", [], |row| {
            row.get::<_, String>(0)
        })
    };
    let original = baseline()?;
    let layout = folder.storage_layout()?;
    db.execute_batch(r#"INSERT INTO storage_view_deletes VALUES('doc','"pending"');"#)?;
    assert!(
        folder
            .rebuild_storage(StorageKind::Blocks)
            .unwrap_err()
            .to_string()
            .contains("待确认删除")
    );
    assert_eq!(folder.view_deletes()?["doc"], "pending");
    assert_eq!(baseline()?, original);
    db.execute_batch(
        "DELETE FROM storage_view_deletes;
         CREATE TRIGGER fail_start BEFORE UPDATE ON storage_settings
         WHEN json_extract(NEW.payload, '$.rebuilding') = 'blocks'
         BEGIN SELECT RAISE(ABORT, 'failed marker'); END;",
    )?;
    let error = folder.rebuild_storage(StorageKind::Blocks).unwrap_err();
    assert!(error.to_string().contains("failed marker"), "{error:#}");
    assert_eq!(baseline()?, original);
    assert_eq!(folder.storage_layout()?, layout);
    assert_eq!(fs::read(dir.join("doc"))?, b"local");
    db.execute("DROP TRIGGER fail_start", [])?;
    folder.rebuild_storage(StorageKind::Blocks)?;
    assert!(folder.storage_layout()?.ready(StorageKind::Blocks));
    Ok(())
}

#[tokio::test]
async fn interrupted_final_commit_resumes_both_directions_without_losing_state()
-> anyhow::Result<()> {
    use rustsync::{
        Availability,
        StorageKind::{Blocks, Files},
    };

    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("repo");
    fs::create_dir_all(dir.join("empty"))?;
    let device = Receiver::open_device(&tmp.path().join("device"))?;
    let mut folder = FolderReplica::open(&device, &dir)?;
    folder.initialize_files()?;
    let mut options = folder.storage_options()?;
    options.history_limit = 0;
    options.history_days = 7;
    options.idle_days = 2;
    folder.set_storage_options(options)?;
    fs::write(dir.join("doc"), b"original")?;
    folder.create_repository().await?;
    folder.set_policy("doc", Availability::Pinned)?;
    let db = rusqlite::Connection::open(dir.join(".RustSync/index.sqlite3"))?;
    for (source, target) in [(Files, Blocks), (Blocks, Files)] {
        let original = folder.storage_layout()?;
        assert!(original.ready(source));
        db.execute_batch(
            r#"
            INSERT INTO storage_view_moves VALUES('doc','["old","new"]');
            CREATE TRIGGER fail_finish BEFORE UPDATE ON storage_settings
            WHEN json_extract(OLD.payload, '$.rebuilding') IS NOT NULL
             AND json_extract(NEW.payload, '$.rebuilding') IS NULL
            BEGIN SELECT RAISE(ABORT, 'failed finish'); END;"#,
        )?;
        let error = folder.rebuild_storage(target).unwrap_err();
        assert!(error.to_string().contains("failed finish"), "{error:#}");
        assert_eq!(dir.join("doc").exists(), target == Files);
        drop(folder);
        folder = FolderReplica::open(&device, &dir)?;
        folder.enable_file_history()?;
        let pending = folder.storage_layout()?;
        assert_eq!(pending.kind, Some(source));
        assert_eq!(pending.rebuilding, Some(target));
        assert_eq!(pending.options, original.options);
        assert!(!pending.ready(source) && !pending.ready(target));
        assert_eq!(folder.view_moves()?["doc"].1, "new");
        assert!(folder.rebuild_storage(source).is_err());
        assert!(folder.set_storage_options(original.options).is_err());
        assert_eq!(folder.storage_layout()?, pending);
        db.execute("DROP TRIGGER fail_finish", [])?;
        folder.rebuild_storage(target)?;
        let complete = folder.storage_layout()?;
        assert!(complete.ready(target));
        options.block_store = target == Blocks;
        assert_eq!(complete.options, options);
        assert!(folder.view_moves()?.is_empty());
        let entry = folder.index()?.unwrap().files.remove(0);
        assert!(entry.pinned && entry.local);
        assert_eq!(blocks::verify(&dir)?.damaged, 0);
    }
    assert_eq!(fs::read(dir.join("doc"))?, b"original");
    assert!(dir.join("empty").is_dir());
    Ok(())
}

#[tokio::test]
async fn files_blocks_files_preserves_versions_without_a_working_mirror() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("repo");
    fs::create_dir(&work)?;
    let dev = Receiver::open_device(&tmp.path().join("dev"))?;
    let folder = FolderReplica::open(&dev, &work)?;
    folder.initialize_files()?;
    let path = work.join("doc.txt");
    fs::write(&path, "first")?;
    let key = folder.create_repository().await?;
    // Simulate a pre-upgrade revision that survives an external overwrite.
    let legacy = work.join(".RustSync/cache");
    fs::create_dir_all(&legacy)?;
    fs::write(legacy.join(blake3::hash(b"first").to_string()), b"first")?;
    fs::write(&path, "second")?;
    folder.sync(&key, true, true).await?;
    let before = blocks::file_history_page(&work, "doc.txt", None)?;
    assert_eq!(before.history_count, 1);
    let old = before.versions[0].id;
    let copy = fs::read_dir(work.join(".RustSync/history").join(old.to_string()))?
        .next()
        .unwrap()?
        .path();
    let name = copy.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("doc_") && name.ends_with(".txt") && name.len() == 23,
        "{name}"
    );
    assert_eq!(fs::read(&copy)?, b"first");
    folder.rebuild_storage(StorageKind::Blocks)?;
    assert!(!path.exists());
    assert!(!copy.exists());
    assert!(folder.index()?.unwrap().files[0].local);
    folder.sync(&key, true, true).await?;
    assert!(!path.exists());
    let body = work
        .join(".RustSync/cache")
        .join(blake3::hash(b"second").to_string());
    assert!(!body.exists(), "packed content duplicated in cache");
    fs::write(&path, "third")?;
    folder.sync(&key, true, true).await?;
    assert!(!path.exists());
    let history = blocks::file_history_page(&work, "doc.txt", None)?;
    assert_eq!(history.history_count, 2);
    assert_eq!(blocks::verify(&work)?.damaged, 0);
    folder.rebuild_storage(StorageKind::Files)?;
    assert_eq!(fs::read(&path)?, b"third");
    for saved in &history.versions {
        let dir = work.join(".RustSync/history").join(saved.id.to_string());
        let path = fs::read_dir(dir)?.next().unwrap()?.path();
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("doc_")
        );
        assert_eq!(
            fs::read(path)?,
            if saved.id == old {
                b"first".to_vec()
            } else {
                b"second".to_vec()
            }
        );
    }
    blocks::restore(&work, old)?;
    assert_eq!(fs::read(&path)?, b"first");
    folder.sync(&key, true, true).await?;
    assert_eq!(
        blocks::file_history_page(&work, "doc.txt", None)?.history_count,
        3
    );
    blocks::remove_history(&work, old)?;
    assert!(!copy.exists());
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn interrupted_conversion_is_resumable() -> anyhow::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("work");
    fs::create_dir(&work)?;
    let dev = Receiver::open_device(&tmp.path().join("device"))?;
    let folder = FolderReplica::open(&dev, &work)?;
    folder.initialize_files()?;
    for f in ["a", "b"] {
        fs::write(work.join(f), "same content")?;
    }
    let key = folder.create_repository().await?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(work.join("b"))?;
    assert!(folder.rebuild_storage(StorageKind::Blocks).is_err());
    assert_eq!(folder.pending_storage()?, Some(StorageKind::Blocks));
    assert_eq!(fs::read(work.join("b"))?, b"same content");
    drop(lock);
    drop(folder);
    let folder = FolderReplica::open(&dev, &work)?;
    assert!(folder.sync(&key, true, true).await.is_err());
    assert!(folder.rebuild_storage(StorageKind::Files).is_err());
    folder.rebuild_storage(StorageKind::Blocks)?;
    assert!(!work.join("a").exists() && !work.join("b").exists());
    folder.rebuild_storage(StorageKind::Files)?;
    for f in ["a", "b"] {
        assert_eq!(fs::read(work.join(f))?, b"same content");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn packed_peers_exchange_edits_and_keep_snapshots() -> anyhow::Result<()> {
    use rustsync::{ShareCodeKind, snapshots};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let a = Receiver::open_device(&root.join("a"))?;
    let b = Receiver::open_device(&root.join("b"))?;
    let addr = "127.0.0.1:0".parse()?;
    let _a = a.start_peer(addr).await?;
    let _b = b.start_peer(addr).await?;
    let src = root.join("source");
    let dst = root.join("dest");
    fs::create_dir(&src)?;
    fs::create_dir(&dst)?;
    let fa = FolderReplica::open(&a, &src)?;
    let fb = FolderReplica::open(&b, &dst)?;
    fa.initialize_files()?;
    fb.initialize_files()?;
    let mut data = vec![0; 3 * 1024 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut data);
    let first = blake3::hash(&data).to_string();
    fs::write(src.join("video"), &data)?;
    let key = fa.create_repository().await?;
    fa.rebuild_storage(StorageKind::Blocks)?;
    let _serve = fa.serve();
    fb.join_repository(&fa.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    fb.rebuild_storage(StorageKind::Blocks)?;
    fb.sync(&key, true, true).await?;
    assert!(!dst.join("video").exists());
    assert_eq!(
        fb.cloud_range("video", &first, 65531, 4096).await?.unwrap(),
        data[65531..65531 + 4096]
    );
    fb.set_sync_mode(rustsync::SyncMode::Selective).unwrap();
    fb.release("video").await?;
    assert!(!fb.index()?.unwrap().files[0].local);
    fb.rebuild_storage(StorageKind::Files)?;
    assert!(!dst.join("video").exists());
    fb.rebuild_storage(StorageKind::Blocks)?;
    fb.prepare_edit_base("video", &first).await?;
    let mut base = fb.stage_edit("video", &first).await?;
    std::io::Seek::rewind(&mut base)?;
    let mut hash = blake3::Hasher::new();
    hash.update_reader(base)?;
    assert_eq!(hash.finalize().to_string(), first);
    fb.download("video").await?;
    fb.set_sync_mode(rustsync::SyncMode::Full)?;
    assert!(fb.index()?.unwrap().files[0].local);
    let snap = snapshots::create(&dst)?;
    data[65535] ^= 1;
    let input = root.join("edit");
    fs::write(&input, &data)?;
    let second = fa.commit_view_file("video", Some(&first), fs::File::open(input)?)?;
    fb.sync(&key, true, true).await?;
    assert_eq!(
        fb.cloud_range("video", &second, 65531, 4096)
            .await?
            .unwrap(),
        data[65531..65531 + 4096]
    );
    assert_eq!(
        blocks::file_history_page(&dst, "video", None)?.history_count,
        1
    );
    assert!(blocks::inspect(&dst)?.stored_bytes < (data.len() * 2) as i64);
    fb.rename("video", "renamed").await?;
    assert_eq!(
        fb.cloud_range("renamed", &second, 65531, 4096)
            .await?
            .unwrap(),
        data[65531..65531 + 4096]
    );
    fb.delete_everywhere("renamed", &[("renamed".into(), second)].into())
        .await?;
    assert!(!snapshots::list(&dst, true, None)?.items.is_empty());
    assert_eq!(blocks::verify(&dst)?.damaged, 0);
    let recovered = dst.join(snapshots::recover(&dst, snap)?);
    assert_eq!(
        blake3::hash(&fs::read(recovered.join("video"))?).to_string(),
        first
    );
    Ok(())
}

#[tokio::test]
async fn restore_into_packed_store_checks_identity_and_preserves_recent_edit() -> anyhow::Result<()>
{
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("work");
    fs::create_dir(&work)?;
    let dev = Receiver::open_device(&tmp.path().join("state"))?;
    let folder = FolderReplica::open(&dev, &work)?;
    fs::write(work.join("doc"), "January")?;
    let key = folder.create_repository().await?;
    folder.enable_file_history()?;
    fs::write(work.join("doc"), "February")?;
    folder.sync(&key, true, true).await?;
    let first = blocks::file_history_page(&work, "doc", None)?.versions[0].id;
    folder.rebuild_storage(StorageKind::Blocks)?;
    assert!(folder.restore_version(first, "other").is_err());
    folder.restore_version(first, "doc")?;
    assert!(!work.join("doc").exists());
    assert_eq!(
        folder.index()?.unwrap().files[0].content_hash,
        blake3::hash(b"January").to_string()
    );
    assert_eq!(
        blocks::file_history_page(&work, "doc", None)?.history_count,
        2
    );
    let edit = tmp.path().join("new");
    fs::write(&edit, "March")?;
    assert!(
        folder
            .commit_view_file(
                "doc",
                Some(&blake3::hash(b"February").to_string()),
                fs::File::open(edit)?
            )
            .is_err()
    );
    folder.rebuild_storage(StorageKind::Files)?;
    assert_eq!(fs::read(work.join("doc"))?, b"January");
    Ok(())
}

#[tokio::test]
async fn corrupt_history_stops_conversion_before_removal_and_retry_verifies_again()
-> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("work");
    fs::create_dir(&work)?;
    let dev = Receiver::open_device(&tmp.path().join("state"))?;
    let folder = FolderReplica::open(&dev, &work)?;
    folder.initialize_files()?;
    let doc = work.join("报告.final.txt");
    fs::write(&doc, "version one")?;
    let key = folder.create_repository().await?;
    let legacy = work.join(".RustSync/cache");
    fs::create_dir_all(&legacy)?;
    fs::write(
        legacy.join(blake3::hash(b"version one").to_string()),
        b"version one",
    )?;
    fs::write(&doc, "unpublished")?;
    assert!(folder.rebuild_storage(StorageKind::Blocks).is_err());
    assert_eq!(folder.pending_storage()?, None);
    folder.sync(&key, true, true).await?;
    let id = blocks::file_history_page(&work, "报告.final.txt", None)?.versions[0].id;
    let archive = fs::read_dir(work.join(".RustSync/history").join(id.to_string()))?
        .next()
        .unwrap()?
        .path();
    assert!(
        archive
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("报告.final_")
    );
    fs::write(&archive, "unverified!")?;
    assert_eq!(blocks::verify(&work)?.damaged, 1);
    assert!(folder.rebuild_storage(StorageKind::Blocks).is_err());
    assert_eq!(fs::read(&doc)?, b"unpublished");
    assert_eq!(fs::read(&archive)?, b"unverified!");
    assert_eq!(folder.pending_storage()?, Some(StorageKind::Blocks));
    fs::write(&archive, "version one")?;
    folder.rebuild_storage(StorageKind::Blocks)?;
    assert!(!doc.exists() && !archive.exists());
    assert_eq!(blocks::verify(&work)?.damaged, 0);
    folder.restore_version(id, "报告.final.txt")?;
    folder.rebuild_storage(StorageKind::Files)?;
    assert_eq!(fs::read(&doc)?, b"version one");
    let mut opts = folder.storage_options()?;
    opts.history_limit = 0;
    folder.set_storage_options(opts)?;
    assert_eq!(
        blocks::file_history_page(&work, "报告.final.txt", None)?.history_count,
        0
    );
    assert_eq!(fs::read(&doc)?, b"version one");
    Ok(())
}

#[tokio::test]
async fn removal_blocks_on_unrecovered_late_edit() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("repo");
    fs::create_dir(&work)?;
    let dev = Receiver::open_device(&tmp.path().join("dev"))?;
    let folder = FolderReplica::open(&dev, &work)?;
    let key = folder.create_repository().await?;
    let slot = work.join(".RustSync/pending-release-interrupted");
    fs::create_dir(&slot)?;
    folder.check_removal(&key)?;
    fs::write(slot.join("doc"), b"only edit")?;
    fs::write(work.join("doc"), b"replacement")?;
    let error = folder.check_removal(&key).unwrap_err();
    assert!(error.to_string().contains("pending-release-interrupted"));
    let removal = work
        .canonicalize()?
        .join(".RustSync-removing-abcdefghijklmnop");
    fs::create_dir(&removal)?;
    assert!(folder.stage_removal(&key, &removal).is_err());
    assert_eq!(fs::read(slot.join("doc"))?, b"only edit");
    assert_eq!(fs::read(work.join("doc"))?, b"replacement");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn packed_updates_mix_resume_and_new_manifests_without_losing_history() -> anyhow::Result<()>
{
    use rustsync::{ShareCodeKind, StorageOptions, snapshots};
    let tmp = tempfile::tempdir()?;
    let [src, dst, out] = ["src", "dst", "out"].map(|part| tmp.path().join(part));
    for dir in [&src, &dst, &out] {
        fs::create_dir(dir)?;
    }
    let mut originals = vec![];
    for i in 0..4u64 {
        let mut data = vec![0; 600 * 1024];
        blake3::Hasher::new()
            .update(&i.to_le_bytes())
            .finalize_xof()
            .fill(&mut data);
        fs::write(src.join(i.to_string()), &data)?;
        originals.push(data);
    }
    let a = Receiver::open(&tmp.path().join("a"))?;
    let b = Receiver::open(&tmp.path().join("b"))?;
    let addr = "127.0.0.1:0".parse()?;
    let _a = a.start_peer(addr).await?;
    let _b = b.start_peer(addr).await?;
    let host = a.host_folder(&src).await?;
    host.set_storage_options(StorageOptions {
        block_store: true,
        history_limit: 3,
        ..Default::default()
    })?;
    let code = host.share_code(ShareCodeKind::Permanent).await?;
    let peer = FolderReplica::open(&b, &dst)?;
    peer.rebuild_storage(StorageKind::Blocks)?;
    peer.sync(&code, true, true).await?;
    let snap = snapshots::create(&dst)?;
    let db = rusqlite::Connection::open(dst.join(".RustSync/blocks.sqlite3"))?;
    let mut hashes = vec![];
    for (i, body) in originals.iter().enumerate() {
        let mut data = body.clone();
        for byte in &mut data[204800..208896] {
            *byte ^= 1;
        }
        fs::write(src.join(i.to_string()), &data)?;
        hashes.push(blake3::hash(&data).to_string());
    }
    // File 0 already has the first verified block of the new version.
    db.execute(
        "INSERT INTO adaptive_targets(target) VALUES(?1)",
        [&hashes[0]],
    )?;
    assert_eq!(
        db.execute(
            "INSERT INTO incoming(target,hash,size)
        SELECT ?1,p.hash,b.size FROM parts p JOIN blocks b ON p.hash=b.hash
        JOIN versions v ON v.id=p.version WHERE v.path='0' AND v.current=1 AND p.seq=0",
            [&hashes[0]]
        )?,
        1
    );
    host.scan_directory(true).await?;
    let report = peer.sync(&code, true, true).await?;
    assert_eq!(report.downloaded_bytes, 376_972);
    assert_eq!(
        db.query_row("SELECT count(*) FROM incoming", [], |r| r.get::<_, i64>(0))?,
        0
    );
    for (i, body) in originals.iter().enumerate() {
        let name = i.to_string();
        let versions = blocks::timeline(&dst, &name, None)?;
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].hash, hashes[i]);
        let file = blocks::export_version(&dst, &name, versions[1].id, &out)?;
        assert_eq!(blake3::hash(&fs::read(file)?), blake3::hash(body));
    }
    let tree = out.join(snapshots::export(&dst, snap, None, &out)?);
    for (i, body) in originals.iter().enumerate() {
        assert_eq!(
            blake3::hash(&fs::read(tree.join(i.to_string()))?),
            blake3::hash(body)
        );
    }
    assert_eq!(blocks::verify(&dst)?.damaged, 0);
    Ok(())
}
