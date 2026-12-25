use anyhow::Result;
use rustsync::{Availability, FolderReplica, Receiver, ShareCodeKind, SyncMode, blocks};
use std::{fs, path::Path};

fn device(root: &Path, id: &str) -> Result<(Receiver, FolderReplica)> {
    let receiver = Receiver::open_device(&root.join(id))?;
    let path = root.join(format!("{id}-files"));
    fs::create_dir_all(&path)?;
    let folder = FolderReplica::open(&receiver, &path)?;
    if folder.repository_pairing()?.is_none() {
        folder.initialize_files()?;
    }
    Ok((receiver, folder))
}

async fn sync(f: &FolderReplica, key: &str) -> Result<()> {
    Box::pin(f.sync(key, true, false)).await?;
    Ok(())
}

fn history(folder: &FolderReplica, path: &str, expected: &[&str]) -> Result<()> {
    let page = blocks::file_history_page(&folder.directory, path, None)?;
    let actual = page
        .versions
        .iter()
        .map(|v| v.hash.clone())
        .collect::<Vec<_>>();
    let wanted = expected
        .iter()
        .map(|v| blake3::hash(v.as_bytes()).to_string())
        .collect::<Vec<_>>();
    assert_eq!(actual, wanted, "{:?}/{path}", folder.directory);
    Ok(())
}
async fn keep_replica(root: &Path, a: &Receiver, f: &FolderReplica) -> Result<impl Sized> {
    let (b, other) = device(root, "replica")?;
    let addr = "127.0.0.1:0".parse()?;
    let an = a.start_peer(addr).await?;
    let bn = b.start_peer(addr).await?;
    let sa = f.serve();
    sync(&other, &f.share_code(ShareCodeKind::Temporary).await?).await?;
    let sb = other.serve();
    Ok((an, bn, sa, sb, b, other))
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_redownload_history() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, src) = device(tmp.path(), "src")?;
    let (b, dst) = device(tmp.path(), "dst")?;
    let bind = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(bind).await?;
    let _bn = b.start_peer(bind).await?;
    fs::write(src.directory.join("doc"), "v1")?;
    let key = src.create_repository().await?;
    let _sa = src.serve();
    sync(&dst, &src.share_code(ShareCodeKind::Permanent).await?).await?;
    let _sb = dst.serve();
    fs::write(src.directory.join("doc"), "updated-v2")?;
    sync(&src, &key).await?;
    sync(&dst, &key).await?;
    history(&dst, "doc", &["v1"])?;
    let p = dst.directory.join("doc");
    assert_eq!(fs::read(&p)?, b"updated-v2");
    assert!(dst.release("doc").await.is_err());
    assert!(dst.set_policy("doc", Availability::Online).is_err());
    dst.set_sync_mode(SyncMode::Selective)?;
    fs::remove_file(&p)?;
    sync(&dst, &key).await?;
    assert!(!p.exists());
    history(&dst, "doc", &["v1"])?;
    dst.download_for_user("doc", true).await?;
    assert_eq!(fs::read(&p)?, b"updated-v2");
    history(&dst, "doc", &["v1"])?;
    dst.release("doc").await?;
    history(&dst, "doc", &["v1"])?;
    dst.pin_paths(vec!["doc".into()])?;
    sync(&dst, &key).await?;
    history(&dst, "doc", &["v1"])?;
    let old = blocks::file_history_page(&dst.directory, "doc", None)?.versions[0].id;
    dst.restore_version(old, "doc")?;
    assert_eq!(fs::read(&p)?, b"v1");
    Ok(())
}

#[tokio::test]
async fn review_parent_replace() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, f) = device(tmp.path(), "a")?;
    let parent = f.directory.join("mount");
    fs::create_dir(&parent)?;
    fs::write(parent.join("data"), "safe")?;
    let key = f.create_repository().await?;
    let _peer = keep_replica(tmp.path(), &a, &f).await?;
    f.set_sync_mode(SyncMode::Selective)?;
    f.pin_paths(vec!["mount/data".into()])?;
    sync(&f, &key).await?;
    assert!(f.index()?.unwrap().files[0].pinned);
    fs::rename(&parent, tmp.path().join("other-volume"))?;
    fs::create_dir(&parent)?;
    sync(&f, &key).await?;
    let index = f.index()?.unwrap();
    eprintln!(
        "after parent replacement: pinned={} exists={}",
        index.files[0].pinned,
        parent.join("data").exists()
    );
    assert!(index.files[0].pinned);
    assert_eq!(fs::read(parent.join("data"))?, b"safe");
    Ok(())
}
