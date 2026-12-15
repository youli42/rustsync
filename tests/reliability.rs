use anyhow::Result;
use rustsync::{FolderReplica, Receiver, ShareCodeKind};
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
