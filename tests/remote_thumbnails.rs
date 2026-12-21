use anyhow::Result;
use rustsync::{FolderReplica, Receiver, ShareCodeKind, SyncMode};
use std::fs;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_index_refresh_fetches_new_thumbnails_without_originals() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let a = Receiver::open_device(&root.join("a"))?;
    let b = Receiver::open_device(&root.join("b"))?;
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    fs::create_dir(root.join("source"))?;
    fs::create_dir(root.join("target"))?;
    let source = FolderReplica::open(&a, &root.join("source"))?;
    let target = FolderReplica::open(&b, &root.join("target"))?;
    source.initialize_files()?;
    target.initialize_files()?;
    let key = source.create_repository().await?;
    let _serve = source.serve();
    target.set_sync_mode(SyncMode::Selective)?;
    target
        .join_repository(&source.share_code(ShareCodeKind::Temporary).await?)
        .await?;
    let _target = target.serve();
    let mut options = source.storage_options()?;
    options.generate_for_peers = true;
    source.set_storage_options(options)?;
    image::RgbImage::new(320, 160).save(source.directory.join("new.png"))?;
    Box::pin(source.sync(&key, false, true)).await?;
    let mut options = target.storage_options()?;
    options.thumbnails = true;
    target.set_storage_options(options)?;
    target.sync_index_only(&key).await?;
    let index = target.index()?.unwrap();
    let file = index.files.iter().find(|f| f.path == "new.png").unwrap();
    assert!(file.has_preview && !file.local);
    assert!(!target.directory.join("new.png").exists());
    assert!(!target.preview("new.png")?.jpeg.is_empty());
    Ok(())
}
