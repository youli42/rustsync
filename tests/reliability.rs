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
async fn missing_plain_head_is_reconstructed_before_edit_and_restart() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (a, folder) = device(temp.path(), "a")?;
    let doc = folder.directory.join("doc");
    fs::write(&doc, "v1")?;
    let key = folder.create_repository().await?;
    let body = folder
        .directory
        .join(".RustSync/cache")
        .join(blake3::hash(b"v1").to_string());
    fs::remove_file(&body)?;
    sync(&folder, &key, false).await?;
    assert_eq!(fs::read(&body)?, b"v1");
    fs::write(&body, "xx")?;
    sync(&folder, &key, true).await?;
    assert_eq!(fs::read(&body)?, b"v1");
    fs::write(&doc, "v2")?;
    sync(&folder, &key, true).await?;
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
async fn edit_before_cache_repair_preserves_the_missing_version_identity() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (a, folder) = device(temp.path(), "a")?;
    let doc = folder.directory.join("doc");
    fs::write(&doc, "old")?;
    let key = folder.create_repository().await?;
    let hash = blake3::hash(b"old").to_string();
    let cache = folder.directory.join(".RustSync/cache").join(&hash);
    fs::remove_file(&cache)?;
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
