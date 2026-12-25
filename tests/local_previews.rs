use anyhow::Result;
use rustsync::{FolderReplica, Receiver, StorageKind};
use std::fs;
#[tokio::test]
async fn enabling_previews_indexes_existing_packed_image_offline() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let receiver = Receiver::open_device(&temp.path().join("device"))?;
    let path = temp.path().join("files");
    fs::create_dir(&path)?;
    let repo = FolderReplica::open(&receiver, &path)?;
    repo.initialize_files()?;
    image::RgbImage::new(300, 200).save(path.join("pic.png"))?;
    let key = repo.create_repository().await?;
    repo.rebuild_storage(StorageKind::Blocks)?;
    assert!(!path.join("pic.png").exists());
    assert!(repo.offline_preview("pic.png").is_err());
    let mut options = repo.storage_options()?;
    options.thumbnails = true;
    repo.set_storage_options(options)?;
    repo.sync_index_only(&key).await?;
    let bytes = repo.offline_preview("pic.png")?;
    assert!(!bytes.is_empty());
    assert!(repo.index()?.unwrap().files[0].has_preview);
    options.thumbnails = false;
    repo.set_storage_options(options)?;
    assert!(repo.offline_preview("pic.png").is_err());
    assert!(
        fs::read_dir(path.join(".RustSync/offline-previews"))?
            .next()
            .is_none()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_preview_is_content_bound_and_survives_release_without_body_reads() -> Result<()> {
    use rustsync::{ShareCodeKind, SyncMode};
    let temp = tempfile::tempdir()?;
    let mut devices = Vec::new();
    for id in ["source", "local"] {
        let device = Receiver::open_device(&temp.path().join(id))?;
        let dir = temp.path().join(format!("{id}-files"));
        fs::create_dir(&dir)?;
        let folder = FolderReplica::open(&device, &dir)?;
        folder.initialize_files()?;
        devices.push((device, folder));
    }
    let [(a, src), (b, dst)] = devices.as_slice() else {
        unreachable!()
    };
    let addr = "127.0.0.1:0".parse()?;
    let _an = a.start_peer(addr).await?;
    let _bn = b.start_peer(addr).await?;
    image::RgbImage::new(320, 240).save(src.directory.join("pic.png"))?;
    let key = src.create_repository().await?;
    let _sa = src.serve();
    Box::pin(dst.sync(
        &src.share_code(ShareCodeKind::Temporary).await?,
        true,
        false,
    ))
    .await?;
    let _sb = dst.serve();
    let mut options = dst.storage_options()?;
    options.thumbnails = true;
    dst.set_storage_options(options)?;
    dst.set_sync_mode(SyncMode::Selective)?;
    dst.sync_index_only(&key).await?;
    let old = dst.offline_preview("pic.png")?;
    dst.release("pic.png").await?;
    let received = b.transfer_status().received_bytes;
    for _ in 0..3 {
        assert_eq!(dst.offline_preview("pic.png")?, old);
    }
    assert_eq!(b.transfer_status().received_bytes, received);
    assert!(!dst.directory.join("pic.png").exists());
    image::RgbImage::from_pixel(320, 240, image::Rgb([255, 0, 0]))
        .save(src.directory.join("pic.png"))?;
    Box::pin(src.sync(&key, true, true)).await?;
    dst.sync_index_only(&key).await?;
    assert!(dst.offline_preview("pic.png").is_err());
    dst.download_for_user("pic.png", true).await?;
    assert_ne!(dst.offline_preview("pic.png")?, old);
    Ok(())
}
