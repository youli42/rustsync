use anyhow::Result;
use rustsync::{FolderReplica, Receiver, ShareCodeKind, blocks};
use std::{fs, path::Path};

fn device(root: &Path, name: &str) -> Result<(Receiver, FolderReplica)> {
    let receiver = Receiver::open_device(&root.join(name))?;
    let dir = root.join(format!("{name}-files"));
    fs::create_dir_all(&dir)?;
    let folder = FolderReplica::open(&receiver, &dir)?;
    if folder.repository_pairing()?.is_none() {
        folder.initialize_files()?;
    }
    Ok((receiver, folder))
}

async fn sync(folder: &FolderReplica, key: &str, force: bool) -> Result<()> {
    Box::pin(folder.sync(key, true, force)).await?;
    Ok(())
}

#[tokio::test]
async fn migration_seeds_all_paths_before_retiring_a_shared_cache_body() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let device = Receiver::open_device(&tmp.path().join("device"))?;
    let dir = tmp.path().join("legacy");
    fs::create_dir(&dir)?;
    let folder = FolderReplica::open(&device, &dir)?;
    for path in ["a", "b"] {
        fs::write(dir.join(path), "original")?;
    }
    // Legacy repositories have a shared cache body, but no plain version heads.
    let key = folder.create_repository().await?;
    let cache = dir
        .join(".RustSync/cache")
        .join(blake3::hash(b"original").to_string());
    assert!(cache.exists());
    fs::write(dir.join("b"), "edited")?;
    folder.enable_file_history()?;
    sync(&folder, &key, true).await?;
    let history = blocks::file_history_page(&dir, "b", None)?;
    assert_eq!(history.history_count, 1);
    let copy = blocks::recover_copy(&dir, history.versions[0].id)?;
    assert_eq!(fs::read(dir.join(copy).join("b"))?, b"original");
    assert_eq!(fs::read(dir.join("b"))?, b"edited");
    assert!(!cache.exists());
    Ok(())
}

#[tokio::test]
async fn plain_migration_removes_duplicates_and_preserves_overwritten_legacy_body() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (a, folder) = device(temp.path(), "a")?;
    let doc = folder.directory.join("doc");
    fs::write(&doc, "v1")?;
    let key = folder.create_repository().await?;
    let body = folder
        .directory
        .join(".RustSync/cache")
        .join(blake3::hash(b"v1").to_string());
    assert!(!body.exists());
    assert_eq!(blocks::inspect(&folder.directory)?.stored_bytes, 0);
    fs::create_dir_all(body.parent().unwrap())?;
    for force in [false, true] {
        fs::write(&body, "v1")?;
        sync(&folder, &key, force).await?;
        assert!(!body.exists());
    }
    // An upgrade after an external edit must archive the only old bytes.
    fs::write(&body, "v1")?;
    fs::write(&doc, "v2")?;
    sync(&folder, &key, true).await?;
    assert!(!body.exists());
    drop((a, folder));
    let (_a, folder) = device(temp.path(), "a")?;
    for force in [false, true] {
        sync(&folder, &key, force).await?;
    }
    assert_eq!(fs::read(&doc)?, b"v2");
    let history = blocks::file_history_page(&folder.directory, "doc", None)?;
    assert_eq!(history.history_count, 1);
    assert_eq!(history.versions[0].hash, blake3::hash(b"v1").to_string());
    assert_eq!(blocks::verify(&folder.directory)?.damaged, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restored_file_requires_a_fresh_peer_check_before_release() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (a, fa) = device(temp.path(), "a")?;
    let (b, fb) = device(temp.path(), "b")?;
    let an = a.start_peer("127.0.0.1:0".parse()?).await?;
    let _bn = b.start_peer("127.0.0.1:0".parse()?).await?;
    fs::write(fa.directory.join("doc"), "v1")?;
    fa.create_repository().await?;
    let sa = fa.serve();
    sync(&fb, &fa.share_code(ShareCodeKind::Temporary).await?, false).await?;
    let _sb = fb.serve();
    let doc = fb.directory.join("doc");
    fb.set_sync_mode(rustsync::SyncMode::Selective).unwrap();
    fb.release("doc").await?;
    assert!(!doc.exists());
    drop(sa);
    an.stop().await?;
    drop((fa, a));
    assert_eq!(fb.release("doc").await?, 0);
    fs::write(&doc, "v1")?;
    assert!(fb.release("doc").await.is_err());
    assert_eq!(fs::read(doc)?, b"v1");
    Ok(())
}

#[tokio::test]
async fn offline_overwrite_retains_version_identity_until_matching_content_returns() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (a, folder) = device(temp.path(), "a")?;
    let doc = folder.directory.join("doc");
    fs::write(&doc, "old")?;
    let key = folder.create_repository().await?;
    let hash = blake3::hash(b"old").to_string();
    let cache = folder.directory.join(".RustSync/cache").join(&hash);
    assert!(!cache.exists());
    fs::write(&doc, "new")?;
    sync(&folder, &key, true).await?;
    drop((a, folder));
    let (_a, folder) = device(temp.path(), "a")?;
    sync(&folder, &key, false).await?;
    let history = blocks::file_history_page(&folder.directory, "doc", None)?;
    assert_eq!(history.versions[0].hash, hash);
    assert_eq!(blocks::verify(&folder.directory)?.damaged, 1);
    assert!(blocks::recover_copy(&folder.directory, history.versions[0].id).is_err());
    assert_eq!(fs::read(&doc)?, b"new");
    // Another file can later bring back the exact missing body.
    fs::write(folder.directory.join("copy"), "old")?;
    sync(&folder, &key, false).await?;
    assert_eq!(blocks::verify(&folder.directory)?.damaged, 0);
    folder.rebuild_storage(rustsync::StorageKind::Blocks)?;
    assert_eq!(blocks::verify(&folder.directory)?.damaged, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_directory_conflicts_preserve_both_and_sync_unrelated_files() -> Result<()> {
    verify_file_directory_conflicts(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn packed_file_directory_conflicts_survive_rebuilding_as_files() -> Result<()> {
    verify_file_directory_conflicts(true).await
}

async fn verify_file_directory_conflicts(packed: bool) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (a, fa) = device(temp.path(), "a")?;
    let (b, fb) = device(temp.path(), "b")?;
    let an = a.start_peer("127.0.0.1:0".parse()?).await?;
    let bn = b.start_peer("127.0.0.1:0".parse()?).await?;
    a.set_direct_hosts(&[bn.bound()])?;
    b.set_direct_hosts(&[an.bound()])?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    sync(&fb, &fa.share_code(ShareCodeKind::Temporary).await?, false).await?;
    let _sb = fb.serve();

    for name in ["shared", "empty"] {
        fs::write(fa.directory.join(name), format!("file-{name}"))?;
        fs::create_dir(fb.directory.join(name))?;
    }
    fs::write(fb.directory.join("shared/child.txt"), "child")?;
    // The usual conflict name is already owned by a different file on B.
    let suffix = blake3::hash(b"shared").to_string();
    let occupied = format!("shared (冲突-{})", &suffix[..12]);
    fs::write(fb.directory.join(&occupied), "keep me")?;
    fs::write(fa.directory.join("other-a.txt"), "other A")?;
    fs::write(fb.directory.join("other-b.txt"), "other B")?;
    // Directory owner receives the concurrent file first.
    sync(&fa, &key, true).await?;
    if packed {
        fa.rebuild_storage(rustsync::StorageKind::Blocks)?;
    }
    sync(&fb, &key, true).await?;
    assert_eq!(fs::read(fb.directory.join("other-a.txt"))?, b"other A");
    assert_eq!(fs::read(fb.directory.join("shared/child.txt"))?, b"child");
    assert!(fb.directory.join("empty").is_dir());
    sync(&fa, &key, true).await?;
    assert_eq!(
        std::io::read_to_string(fa.open_download("other-b.txt")?)?,
        "other B"
    );
    for folder in [&fb, &fa, &fb] {
        sync(folder, &key, true).await?;
    }
    if packed {
        assert_eq!(blocks::verify(&fa.directory)?.damaged, 0);
        fa.rebuild_storage(rustsync::StorageKind::Files)?;
    }
    let mut paths = Vec::new();
    for folder in [&fa, &fb] {
        assert!(folder.directory.join("empty").is_dir());
        assert_eq!(
            fs::read(folder.directory.join("shared/child.txt"))?,
            b"child"
        );
        let index = folder.index()?.unwrap();
        assert_eq!(index.files.len(), 6);
        assert_eq!(fs::read(folder.directory.join(&occupied))?, b"keep me");
        for name in ["shared", "empty"] {
            let copy = index
                .files
                .iter()
                .find(|f| f.path != occupied && f.path.starts_with(&format!("{name} (冲突-")))
                .expect("missing conflict copy");
            assert_eq!(
                fs::read_to_string(folder.directory.join(&copy.path))?,
                format!("file-{name}")
            );
        }
        paths.push(index.files.into_iter().map(|f| f.path).collect::<Vec<_>>());
    }
    assert_eq!(paths[0], paths[1]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg(windows)]
async fn locked_file_directory_conflict_allows_other_downloads_then_retries() -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let temp = tempfile::tempdir()?;
    let (a, fa) = device(temp.path(), "a")?;
    let (b, fb) = device(temp.path(), "b")?;
    let an = a.start_peer("127.0.0.1:0".parse()?).await?;
    let bn = b.start_peer("127.0.0.1:0".parse()?).await?;
    a.set_direct_hosts(&[bn.bound()])?;
    b.set_direct_hosts(&[an.bound()])?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    sync(&fb, &fa.share_code(ShareCodeKind::Temporary).await?, false).await?;
    let _sb = fb.serve();

    fs::create_dir(fb.directory.join("locked"))?;
    fs::write(fb.directory.join("locked/page"), "child")?;
    fs::write(fb.directory.join("free.txt"), "free")?;
    sync(&fb, &key, true).await?;
    let source = fa.directory.join("locked");
    fs::write(&source, "original")?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&source)?;
    let error = sync(&fa, &key, true).await.unwrap_err();
    assert!(format!("{error:#}").contains("文件与目录冲突"), "{error:#}");
    assert_eq!(fs::read(&source)?, b"original");
    assert_eq!(fs::read(fa.directory.join("free.txt"))?, b"free");
    drop(lock);

    sync(&fa, &key, true).await?;
    sync(&fb, &key, true).await?;
    for folder in [&fa, &fb] {
        assert_eq!(fs::read(folder.directory.join("locked/page"))?, b"child");
        let index = folder.index()?.unwrap();
        assert_eq!(index.files.len(), 3);
        let copy = index
            .files
            .iter()
            .find(|f| f.path.starts_with("locked (冲突-"))
            .expect("missing conflict copy after retry");
        assert_eq!(fs::read(folder.directory.join(&copy.path))?, b"original");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn case_conflicts_keep_two_distinct_readable_files_on_both_peers() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (a, fa) = device(temp.path(), "a")?;
    let (b, fb) = device(temp.path(), "b")?;
    let _an = a.start_peer("127.0.0.1:0".parse()?).await?;
    let _bn = b.start_peer("127.0.0.1:0".parse()?).await?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    sync(&fb, &fa.share_code(ShareCodeKind::Temporary).await?, false).await?;
    let _sb = fb.serve();
    fs::write(fa.directory.join("Doc.txt"), "A")?;
    fs::write(fb.directory.join("doc.txt"), "B")?;
    for force in [false, false, false, true] {
        for f in [&fa, &fb] {
            let report = Box::pin(f.sync(&key, true, force)).await?;
            // The case-conflict retry must report the successful peer query.
            assert_eq!(report.peers.attempted, 1);
            assert_eq!(report.peers.succeeded, 1);
        }
        if fa.index()?.unwrap().files.len() == 2 {
            let mut previous = None;
            for f in [&fa, &fb] {
                let files = f.index()?.unwrap().files;
                assert_eq!(files.len(), 2);
                assert_ne!(files[0].path.to_lowercase(), files[1].path.to_lowercase());
                let mut contents = Vec::new();
                for file in &files {
                    assert!(file.local);
                    let data = fs::read(f.directory.join(&file.path))?;
                    assert_eq!(blake3::hash(&data).to_string(), file.content_hash);
                    contents.push(data);
                }
                contents.sort();
                assert_eq!(contents, [b"A", b"B"]);
                let paths: Vec<_> = files.into_iter().map(|e| e.path).collect();
                if let Some(first) = previous.replace(paths.clone()) {
                    assert_eq!(first, paths);
                }
            }
        }
    }
    assert_eq!(fa.index()?.unwrap().files.len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinary_sync_detects_same_length_edit_with_restored_mtime() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (a, fa) = device(temp.path(), "a")?;
    let (b, fb) = device(temp.path(), "b")?;
    let _an = a.start_peer("127.0.0.1:0".parse()?).await?;
    let _bn = b.start_peer("127.0.0.1:0".parse()?).await?;
    let doc = fa.directory.join("doc");
    fs::write(&doc, "v1")?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    sync(&fb, &fa.share_code(ShareCodeKind::Temporary).await?, false).await?;
    let _sb = fb.serve();
    let ts = fs::metadata(&doc)?.modified()?;
    fs::write(&doc, "v2")?;
    fs::OpenOptions::new()
        .write(true)
        .open(&doc)?
        .set_modified(ts)?;
    for _ in 0..3 {
        sync(&fa, &key, false).await?;
        sync(&fb, &key, false).await?;
    }
    assert_eq!(fs::read(&doc)?, b"v2");
    assert_eq!(fs::read(fb.directory.join("doc"))?, b"v2");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinary_peers_keep_only_working_heads_and_can_restore_replaced_bytes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, fa) = device(tmp.path(), "sender")?;
    let (b, fb) = device(tmp.path(), "receiver")?;
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    let old = vec![17_u8; 512 * 1024];
    let new = vec![23_u8; old.len()];
    fs::write(fa.directory.join("doc"), &old)?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    sync(&fb, &fa.share_code(ShareCodeKind::Temporary).await?, false).await?;
    let _sb = fb.serve();
    for f in [&fa, &fb] {
        assert_eq!(fs::read(f.directory.join("doc"))?, old);
        assert_eq!(blocks::inspect(&f.directory)?.stored_bytes, 0);
        assert!(
            !f.directory
                .join(".RustSync/cache")
                .join(blake3::hash(&old).to_string())
                .exists()
        );
    }
    fs::write(fa.directory.join("doc"), &new)?;
    sync(&fa, &key, true).await?;
    sync(&fb, &key, true).await?;
    for f in [&fa, &fb] {
        assert_eq!(fs::read(f.directory.join("doc"))?, new);
        assert!(
            !f.directory
                .join(".RustSync/cache")
                .join(blake3::hash(&new).to_string())
                .exists()
        );
        assert_eq!(blocks::verify(&f.directory)?.damaged, 0);
        let history = blocks::file_history_page(&f.directory, "doc", None)?;
        assert_eq!(history.history_count, 1);
        assert_eq!(history.versions[0].hash, blake3::hash(&old).to_string());
        let copy = blocks::recover_copy(&f.directory, history.versions[0].id)?;
        assert_eq!(fs::read(f.directory.join(copy).join("doc"))?, old);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_history_can_be_filled_from_a_returning_peer_without_touching_the_head()
-> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, fa) = device(tmp.path(), "origin")?;
    let (b, fb) = device(tmp.path(), "other")?;
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    fs::write(fa.directory.join("doc"), "first")?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    sync(&fb, &fa.share_code(ShareCodeKind::Temporary).await?, false).await?;
    // The other repository has not started serving yet.
    fs::write(fa.directory.join("doc"), "later")?;
    sync(&fa, &key, false).await?;
    let id = blocks::file_history_page(&fa.directory, "doc", None)?.versions[0].id;
    assert!(blocks::recover_copy(&fa.directory, id).is_err());
    let _sb = fb.serve();
    fa.ensure_history_body(id).await?;
    let copy = blocks::recover_copy(&fa.directory, id)?;
    assert_eq!(fs::read(fa.directory.join(copy).join("doc"))?, b"first");
    assert_eq!(fs::read(fa.directory.join("doc"))?, b"later");
    assert_eq!(blocks::verify(&fa.directory)?.damaged, 0);
    Ok(())
}
