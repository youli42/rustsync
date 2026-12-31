use anyhow::Result;
use rustsync::{FolderReplica, Receiver, StorageKind};
use std::fs::{self, File};

#[tokio::test]
async fn create_only_directories_in_both_layouts() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let device = Receiver::open_device(&temp.path().join("device"))?;
    let root = temp.path().join("work");
    fs::create_dir_all(root.join("docs"))?;
    fs::write(root.join("docs/original"), b"keep")?;
    let folder = FolderReplica::open(&device, &root)?;
    folder.initialize_files()?;
    folder.create_repository().await?;
    for name in ["", "..", ".RustSync", "a/b", "a\\b", "original"] {
        assert!(folder.create_directory("docs", name).is_err());
    }
    assert!(folder.create_directory("../outside", "bad").is_err());
    assert!(folder.create_directory("missing", "bad").is_err());
    folder.create_directory("docs", "书")?;
    assert!(root.join("docs/书").is_dir());
    assert!(folder.create_directory("docs", "书").is_err());
    assert_eq!(fs::read(root.join("docs/original"))?, b"keep");
    folder.rebuild_storage(StorageKind::Blocks)?;
    folder.create_directory("", "漫画")?;
    folder.create_directory("漫画", "第一卷")?;
    assert!(folder.create_directory("", "漫画").is_err());
    assert!(
        folder
            .index()?
            .unwrap()
            .directories
            .iter()
            .any(|p| p == "漫画/第一卷")
    );
    Ok(())
}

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

#[cfg(feature = "media-library")]
#[tokio::test]
async fn media_move_rebuild() -> Result<()> {
    use serde_json::json;
    let tmp = tempfile::tempdir()?;
    let mut version = None;
    let path = "作品/media.json";
    for n in 0..2 {
        let root = tmp.path().join(format!("work{n}"));
        fs::create_dir_all(root.join("作品"))?;
        if n == 0 {
            fs::write(root.join("作品/1.txt"), "正文")?;
            fs::write(root.join("作品/cover.jpg"), b"cover")?;
            fs::write(
                root.join(path),
                r#"{"schemaVersion":1,"id":"stable","unknown":{"future":42}}"#,
            )?;
        } else {
            for name in ["media.json", "1.txt", "cover.jpg"] {
                fs::rename(
                    tmp.path().join("work0/作品").join(name),
                    root.join("作品").join(name),
                )?;
            }
        }
        let device = Receiver::open_device(&tmp.path().join(format!("state{n}")))?;
        let folder = FolderReplica::open(&device, &root)?;
        folder.initialize_files()?;
        folder.create_repository().await?;
        let before = folder.media_record(path, None, None)?;
        if n == 0 {
            let patch = json!({"id":"stable","title":"海风","tags":["旅行"],"cover":"cover.jpg","chapterFile":"1.txt","illustration":"cover.jpg"});
            let old = before["version"].as_str();
            let result = folder.media_record(path, old, Some(patch.clone()))?;
            assert!(folder.media_record(path, old, Some(patch)).is_err());
            version = Some(result["version"].clone());
            assert_eq!(
                version.as_ref().unwrap(),
                &folder.media_record(path, None, None)?["version"]
            );
            for bad in [
                json!({"id":"stable","cover":"../x"}),
                json!({"id":"stable","star":true}),
            ] {
                assert!(
                    folder
                        .media_record(path, result["version"].as_str(), Some(bad))
                        .is_err()
                );
            }
        } else {
            let data = &before["data"];
            assert_eq!(data["title"], "海风");
            assert_eq!(data["tags"][0], "旅行");
            assert_eq!(data["unknown"]["future"], 42);
            assert_eq!(data["cover"], "cover.jpg");
            assert_eq!(data["id"], "stable");
            assert!(data.get("star").is_none());
            assert_eq!(fs::read(root.join("作品/1.txt"))?, "正文".as_bytes());
            assert!(version.is_some());
        }
    }
    Ok(())
}

#[cfg(feature = "media-library")]
#[tokio::test]
async fn portable_create_and_archive_read() -> Result<()> {
    use serde_json::json;
    use std::io::Write;
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("mixed");
    fs::create_dir(&root)?;
    fs::write(root.join("海风.txt"), "原文")?;
    let archive = root.join("海风.cbz");
    let mut zip = zip::ZipWriter::new(File::create(&archive)?);
    zip.start_file("ComicInfo.xml", zip::write::SimpleFileOptions::default())?;
    let xml = "<ComicInfo><Title>海风</Title></ComicInfo>";
    zip.write_all(xml.as_bytes())?;
    zip.finish()?;
    let original = fs::read(&archive)?;
    assert_eq!(
        rustsync::plugin_io::comic_info(File::open(&archive)?, "海风.cbz")?,
        xml
    );
    let device = Receiver::open_device(&temp.path().join("device"))?;
    let folder = FolderReplica::open(&device, &root)?;
    folder.initialize_files()?;
    folder.create_repository().await?;
    for (name, id) in [
        ("海风.txt", "55c846ee-28c0-4871-a69c-4f4d3bce215f"),
        ("海风.cbz", "c2abc746-f1ac-459f-8671-d9d98c08ed87"),
    ] {
        let path = format!("{name}.media.json");
        let patch = json!({"id":id,"title":name});
        assert!(
            folder
                .media_record(name, None, Some(patch.clone()))
                .is_err()
        );
        folder.media_record(&path, None, Some(patch.clone()))?;
        assert!(folder.media_record(&path, None, Some(patch)).is_err());
        let saved = folder.media_record(&path, None, None)?;
        assert_eq!(saved["data"]["id"], id);
        assert_eq!(saved["data"]["schemaVersion"], 1);
    }
    assert_eq!(original, fs::read(archive)?);
    assert_eq!(fs::read_to_string(root.join("海风.txt"))?, "原文");
    Ok(())
}
