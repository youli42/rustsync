use rustsync::{FolderReplica, Receiver, ShareCodeKind, StorageOptions};
use std::{
    fs,
    io::{Seek, SeekFrom, Write},
    path::Path,
};

fn hash(path: &Path) -> anyhow::Result<blake3::Hash> {
    let mut digest = blake3::Hasher::new();
    digest.update_reader(fs::File::open(path)?)?;
    Ok(digest.finalize())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "large I/O test: allow 6 GiB of temporary storage"]
async fn paged_download_and_upload_over_one_gib() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let (src, dst) = (root.join("src"), root.join("dst"));
    fs::create_dir(&src)?;
    fs::create_dir(&dst)?;
    let path = src.join("large");
    let mut file = fs::File::create(&path)?;
    file.seek(SeekFrom::Start(1 << 30))?;
    file.write_all(b"tail")?;
    drop(file);
    let a = Receiver::open_device(&root.join("a"))?;
    let b = Receiver::open_device(&root.join("b"))?;
    let _an = a.start_peer("127.0.0.1:0".parse()?).await?;
    let _bn = b.start_peer("127.0.0.1:0".parse()?).await?;
    let fa = FolderReplica::open(&a, &src)?;
    let options = StorageOptions {
        block_store: true,
        ..Default::default()
    };
    fa.set_storage_options(options)?;
    let pairing = fa.create_repository().await?;
    let _sa = fa.serve();
    let invite = fa.share_code(ShareCodeKind::Temporary).await?;
    let fb = FolderReplica::open(&b, &dst)?;
    fb.set_storage_options(options)?;
    assert_eq!(fb.join_repository(&invite).await?, pairing);
    let _sb = fb.serve();
    let stats = fb.sync(&pairing, true, false).await?;
    let local = dst.join("large");
    assert_eq!(fs::metadata(&local)?.len(), (1 << 30) + 4);
    assert_eq!(hash(&path)?, hash(&local)?);
    assert!(stats.downloaded_bytes > 0 && stats.downloaded_bytes < 1024 * 1024);
    let before = b.transfer_status().sent_bytes;
    fs::OpenOptions::new()
        .write(true)
        .open(&local)?
        .write_all(b"new")?;
    fb.sync(&pairing, true, true).await?;
    fa.sync(&pairing, true, false).await?;
    let uploaded = b.transfer_status().sent_bytes - before;
    eprintln!(
        "download {} bytes, upload {uploaded} bytes",
        stats.downloaded_bytes
    );
    assert!(uploaded > 0 && uploaded < 1024 * 1024);
    assert_eq!(hash(&path)?, hash(&local)?);
    Ok(())
}
