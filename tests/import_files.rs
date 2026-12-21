use anyhow::Result;
use rustsync::{FolderReplica, Receiver, StorageKind};
use std::fs::{self, File};

#[tokio::test]
async fn importing_is_create_only_in_both_storage_layouts() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let device = Receiver::open_device(&temp.path().join("device"))?;
    let root = temp.path().join("work");
    fs::create_dir_all(root.join("docs"))?;
    let folder = FolderReplica::open(&device, &root)?;
    folder.initialize_files()?;
    folder.create_repository().await?;
    let source = temp.path().join("source");
    fs::write(&source, b"first")?;
    for name in ["../outside", "dir/file", ".RustSync", "bad\\file"] {
        assert!(folder.import_file("", name, File::open(&source)?).is_err());
    }
    assert!(
        folder
            .import_file("missing", "file", File::open(&source)?)
            .is_err()
    );
    folder.import_file("docs", "测试.txt", File::open(&source)?)?;
    fs::write(&source, b"second")?;
    assert!(
        folder
            .import_file("docs", "测试.txt", File::open(&source)?)
            .is_err()
    );
    assert_eq!(fs::read(root.join("docs/测试.txt"))?, b"first");
    folder.rebuild_storage(StorageKind::Blocks)?;
    folder.import_file("", "packed.txt", File::open(&source)?)?;
    assert!(!root.join("packed.txt").exists());
    let index = folder.index()?.unwrap();
    let file = index.files.iter().find(|f| f.path == "packed.txt").unwrap();
    assert!(file.local);
    let mut body = folder.stage_edit("packed.txt", &file.content_hash).await?;
    use std::io::{Read, Seek};
    body.rewind()?;
    let mut content = Vec::new();
    body.read_to_end(&mut content)?;
    assert_eq!(content, b"second");
    Ok(())
}
