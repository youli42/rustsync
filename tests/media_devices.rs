#![cfg(feature = "media-library")]
use anyhow::Result;
use rustsync::{FolderReplica, ReadingPosition, Receiver, ShareCodeKind};
use serde_json::json;
use std::fs;

fn device(root: &std::path::Path, name: &str) -> Result<(Receiver, FolderReplica)> {
    let d = Receiver::open_device(&root.join(name))?;
    let root = root.join(format!("{name}-files"));
    fs::create_dir_all(&root)?;
    let f = FolderReplica::open(&d, &root)?;
    f.initialize_files()?;
    Ok((d, f))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selective_continuation_reads_new_and_updated_positions_only() -> Result<()> {
    verify_selective_continuation(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn packed_selective_continuation_reads_new_and_updated_positions_only() -> Result<()> {
    verify_selective_continuation(true).await
}

async fn verify_selective_continuation(packed: bool) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, fa) = device(tmp.path(), "a")?;
    let (b, fb) = device(tmp.path(), "b")?;
    let an = a.start_peer("127.0.0.1:0".parse()?).await?;
    let bn = b.start_peer("127.0.0.1:0".parse()?).await?;
    a.set_direct_hosts(&[bn.bound()])?;
    b.set_direct_hosts(&[an.bound()])?;
    fs::write(fa.directory.join("unrelated.txt"), "leave online")?;
    fs::write(fa.directory.join("media.json"), br#"{"schemaVersion":1}"#)?;
    let large = "563bcda0-0000-4000-8000-000000000003";
    let work = "563bcda0-0000-4000-8000-000000000000";
    let oversized = format!("rs-read-{work}-{large}.json");
    fs::write(fa.directory.join(&oversized), vec![b' '; 16385])?;
    let key = fa.create_repository().await?;
    let _sa = fa.serve();
    fb.set_sync_mode(rustsync::SyncMode::Selective)?;
    Box::pin(fb.sync(&fa.share_code(ShareCodeKind::Temporary).await?, true, false)).await?;
    if packed {
        fb.rebuild_storage(rustsync::StorageKind::Blocks)?;
    }
    assert!(
        Box::pin(fb.ensure_reading_position(work, large))
            .await
            .is_err()
    );
    assert!(!fb.directory.join(&oversized).exists());
    assert!(fb.media_record("media.json", None, None).is_err());
    assert!(fb.media_records(&["media.json".into()])?[0]["error"].is_string());
    assert!(
        Box::pin(fb.ensure_reading_position("../", large))
            .await
            .is_err()
    );
    let reader = "563bcda0-0000-4000-8000-000000000001";
    let other = "563bcda0-0000-4000-8000-000000000002";
    let path = format!("rs-read-{work}-{reader}.json");
    let pos = |device: &str, page| ReadingPosition {
        work: work.into(),
        device: device.into(),
        chapter: "01.txt".into(),
        hash: "a".repeat(64),
        page,
        scroll: 70,
        offset: None,
        member: None,
        time: u64::from(page),
    };
    fa.reading_position(work, other, None, Some(pos(other, 3)))?;
    let mut version = None;
    for page in [5, 10] {
        let written =
            fa.reading_position(work, reader, version.as_deref(), Some(pos(reader, page)))?;
        version = Some(written["version"].as_str().unwrap().to_owned());
        Box::pin(fb.sync(&key, true, false)).await?;
        assert_eq!(fa.indexed_hash(&path)?, fb.indexed_hash(&path)?);
        assert!(fb.reading_position(work, reader, None, None).is_err());
        Box::pin(fb.ensure_reading_position(work, reader)).await?;
        let read = fb.reading_position(work, reader, None, None)?;
        assert_eq!(read, written);
        assert_eq!(fb.sync_mode()?, rustsync::SyncMode::Selective);
        let local: Vec<_> = fb
            .index()?
            .unwrap()
            .files
            .into_iter()
            .filter(|f| f.local)
            .map(|f| f.path)
            .collect();
        assert_eq!(local, [path.as_str()]);
        assert!(!fb.directory.join("unrelated.txt").exists());
        assert!(
            !fb.directory
                .join(format!("rs-read-{work}-{other}.json"))
                .exists()
        );
    }
    if packed {
        assert_eq!(rustsync::blocks::verify(&fb.directory)?.damaged, 0);
        return Ok(());
    }
    // An unsent local edit must never be replaced by a background fetch.
    fa.reading_position(work, reader, version.as_deref(), Some(pos(reader, 11)))?;
    Box::pin(fb.sync(&key, true, false)).await?;
    fs::write(fb.directory.join(&path), "local change")?;
    assert!(
        Box::pin(fb.ensure_reading_position(work, reader))
            .await
            .is_err()
    );
    assert_eq!(fs::read(fb.directory.join(&path))?, b"local change");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_devices_keep_separate_positions_and_detect_metadata_conflicts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, fa) = device(tmp.path(), "a")?;
    let (b, fb) = device(tmp.path(), "b")?;
    let addr = "127.0.0.1:0".parse()?;
    let an = a.start_peer(addr).await?;
    let bn = b.start_peer(addr).await?;
    a.set_direct_hosts(&[bn.bound()])?;
    b.set_direct_hosts(&[an.bound()])?;
    let key = fa.create_repository().await?;
    let sa = fa.serve();
    let work = "563bcda0-0000-4000-8000-000000000000";
    let left = "563bcda0-0000-4000-8000-000000000001";
    let right = "563bcda0-0000-4000-8000-000000000002";
    let path = "book.txt.media.json";
    let data = json!({"id":work,"title":"海风","illustrations":{"01.txt":["a.jpg","b.png"],"02.txt":["c.jpg"]}});
    fa.media_record(path, None, Some(data.clone()))?;
    let code = fa.share_code(ShareCodeKind::Temporary).await?;
    fb.sync(&code, true, false).await?;
    let sb = fb.serve();
    let old = fb.media_record(path, None, None)?;
    let old_hash = fb.indexed_hash(path)?;
    assert_eq!(old_hash, fa.indexed_hash(path)?);
    assert_eq!(old["data"]["illustrations"]["01.txt"][1], "b.png");
    let pos = |id: &str, page| ReadingPosition {
        work: work.into(),
        device: id.into(),
        chapter: "01.txt".into(),
        hash: "a".repeat(64),
        page,
        scroll: 70,
        offset: Some(u64::from(page) * 4096 + 20),
        member: None,
        time: 1000,
    };
    fa.reading_position(work, left, None, Some(pos(left, 2)))?;
    fb.reading_position(work, right, None, Some(pos(right, 7)))?;
    let mut invalid = pos(left, 2);
    invalid.offset = Some(1);
    assert!(
        fa.reading_position(work, left, None, Some(invalid))
            .is_err()
    );
    let first = fa.media_record(path, None, None)?;
    fa.media_record(
        path,
        first["version"].as_str(),
        Some(json!({"id":work,"title":"新标题"})),
    )?;
    fb.sync(&key, true, false).await?;
    fa.sync(&key, true, false).await?;
    assert_ne!(old_hash, fb.indexed_hash(path)?);
    assert_eq!(fb.indexed_hash(path)?, fa.indexed_hash(path)?);
    assert!(
        fb.media_record(path, old["version"].as_str(), Some(data))
            .is_err()
    );
    assert_eq!(
        fb.media_record(path, None, None)?["data"]["title"],
        "新标题"
    );
    for f in [&fa, &fb] {
        assert_eq!(
            f.reading_position(work, left, None, None)?["data"]["page"],
            2
        );
        assert_eq!(
            f.reading_position(work, right, None, None)?["data"]["page"],
            7
        );
        assert!(
            f.reading_position(work, left, None, Some(pos(left, 9)))
                .is_err()
        );
    }
    sa.stop().await?;
    sb.stop().await?;
    an.stop().await?;
    bn.stop().await?;
    Ok(())
}

#[tokio::test]
async fn preparing_reading_preserves_metadata_and_requires_a_current_duplicate() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let device = Receiver::open_device(&tmp.path().join("device"))?;
    let root = tmp.path().join("works");
    fs::create_dir(&root)?;
    let old = "563bcda0-0000-4000-8000-000000000001";
    let new = "563bcda0-0000-4000-8000-000000000002";
    let first = "a.txt.media.json";
    let copy = "b.txt.media.json";
    let data = json!({"schemaVersion":1,"id":old,"title":"海风","unknown":{"keep":true},"lockedFields":["title"]});
    let original = serde_json::to_vec(&data)?;
    for path in [first, copy] {
        fs::write(root.join(path), &original)?;
    }
    fs::write(root.join("a.txt"), "正文")?;
    fs::write(
        root.join("missing.media.json"),
        r#"{"schemaVersion":1,"title":"旧书"}"#,
    )?;
    fs::write(
        root.join("locked.media.json"),
        r#"{"schemaVersion":1,"id":"old","lockedFields":["id"]}"#,
    )?;
    fs::write(root.join("broken.media.json"), b"oops")?;
    let f = FolderReplica::open(&device, &root)?;
    f.initialize_files()?;
    f.create_repository().await?;
    let created = f.prepare_reading(
        "media.json",
        None,
        "图片",
        "563bcda0-0000-4000-8000-000000000003",
        None,
    )?;
    assert_eq!(created["data"]["type"], "图片");
    assert!(
        f.prepare_reading("media.json", None, "图片", new, None)
            .is_err()
    );
    assert!(
        f.prepare_reading("broken.media.json", None, "漫画", new, None)
            .is_err()
    );
    let locked = f.media_record("locked.media.json", None, None)?;
    assert!(
        f.prepare_reading(
            "locked.media.json",
            locked["version"].as_str(),
            "漫画",
            new,
            None
        )
        .is_err()
    );
    let before = f.media_record(copy, None, None)?;
    let tag = before["version"].as_str();
    for witness in [None, Some(copy), Some("media.json")] {
        assert!(f.prepare_reading(copy, tag, "小说", new, witness).is_err());
    }
    assert!(f.media_record(copy, tag, Some(json!({"id":new}))).is_err());
    let updated = f.prepare_reading(copy, tag, "小说", new, Some(first))?;
    let mut expected = data.clone();
    expected["id"] = json!(new);
    assert_eq!(updated["data"], expected);
    assert_eq!(fs::read(root.join(first))?, original);
    assert_eq!(fs::read_to_string(root.join("a.txt"))?, "正文");
    assert!(
        f.prepare_reading(
            first,
            f.media_record(first, None, None)?["version"].as_str(),
            "小说",
            new,
            Some(copy)
        )
        .is_err()
    );
    let missing = f.media_record("missing.media.json", None, None)?;
    let fixed = f.prepare_reading(
        "missing.media.json",
        missing["version"].as_str(),
        "小说",
        "563bcda0-0000-4000-8000-000000000004",
        None,
    )?;
    assert_eq!(fixed["data"]["title"], "旧书");
    assert!(
        f.prepare_reading(
            "missing.media.json",
            missing["version"].as_str(),
            "小说",
            new,
            None
        )
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn media_and_positions_preserve_formats_limits_and_signed_versions() -> Result<()> {
    for packed in [false, true] {
        let tmp = tempfile::tempdir()?;
        let (_device, folder) = device(tmp.path(), "local")?;
        folder.create_repository().await?;
        if packed {
            folder.rebuild_storage(rustsync::StorageKind::Blocks)?;
        }
        let work = "563bcda0-0000-4000-8000-000000000000";
        let reader = "563bcda0-0000-4000-8000-000000000001";
        let path = format!("rs-read-{work}-{reader}.json");
        let side = "book.media.json";
        let patch = json!({"id":work,"title":"海风"});
        let media = folder.media_record(side, None, Some(patch))?;
        assert_eq!(
            folder.media_records(&[side.into()])?,
            std::slice::from_ref(&media)
        );
        let pos = || ReadingPosition {
            work: work.into(),
            device: reader.into(),
            chapter: "01.txt".into(),
            hash: "a".repeat(64),
            page: 1,
            scroll: 31,
            offset: Some(4100),
            member: None,
            time: 500,
        };
        let saved = folder.reading_position(work, reader, None, Some(pos()))?;
        let version = saved["version"].as_str().unwrap();
        assert_eq!(saved, folder.reading_position(work, reader, None, None)?);
        assert_ne!(version, folder.indexed_hash(&path)?);
        assert_eq!(saved["data"], serde_json::to_value(pos())?);
        if !packed {
            assert_eq!(
                fs::read(folder.directory.join(&path))?,
                serde_json::to_vec(&pos())?
            );
            assert_eq!(
                fs::read(folder.directory.join(side))?,
                serde_json::to_vec_pretty(&media["data"])?
            );
        }
        // Invalid writes use the current version, so a stale tag cannot mask a validation failure.
        for invalid in [
            ReadingPosition {
                offset: Some(1),
                ..pos()
            },
            ReadingPosition {
                device: work.into(),
                ..pos()
            },
            ReadingPosition {
                chapter: "a".repeat(16384),
                ..pos()
            },
        ] {
            assert!(
                folder
                    .reading_position(work, reader, Some(version), Some(invalid))
                    .is_err()
            );
        }
        let huge = json!({"id":work,"title":"a".repeat(262144)});
        assert!(
            folder
                .media_record(side, media["version"].as_str(), Some(huge))
                .is_err()
        );
        assert_eq!(folder.media_record(side, None, None)?, media);
        assert_eq!(folder.reading_position(work, reader, None, None)?, saved);
        let hash = folder.indexed_hash(&path)?;
        let expected = std::collections::BTreeMap::from([(path.clone(), hash.clone())]);
        Box::pin(folder.delete_everywhere(&path, &expected)).await?;
        assert_eq!(
            folder.reading_position(work, reader, None, None)?,
            json!({"version":null,"data":null})
        );
        let recreated = folder.reading_position(work, reader, None, Some(pos()))?;
        assert_eq!(folder.indexed_hash(&path)?, hash);
        assert_ne!(recreated["version"], saved["version"]);
        assert!(
            folder
                .reading_position(work, reader, Some(version), Some(pos()))
                .is_err()
        );
        // Unrelated event bodies must stay outside a single-position read.
        let db = rusqlite::Connection::open(folder.directory.join(".RustSync/index.sqlite3"))?;
        db.execute("UPDATE member_events SET event=x'00' WHERE path=?1", [side])?;
        assert_eq!(
            folder.reading_position(work, reader, None, None)?,
            recreated
        );
    }
    Ok(())
}

#[tokio::test]
async fn library_references_obey_the_same_rules_as_repository_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (_device, folder) = device(tmp.path(), "rules")?;
    folder.create_repository().await?;
    let work = "563bcda0-0000-4000-8000-000000000001";
    let reader = "563bcda0-0000-4000-8000-000000000002";
    let saved = folder.media_record(
        "media.json",
        None,
        Some(json!({
            "id":work,"illustrations":{"chapter.txt":["art/01.jpg"]}
        })),
    )?;
    for invalid in [
        json!({"cover":"art/.rustsync/index.sqlite3"}),
        json!({"illustrations":{"chapter.txt":["../secret"]}}),
        json!({"illustrations":{"C:/chapter.txt":["art/01.jpg"]}}),
        json!({"chapterFile":"chapter.txt."}),
    ] {
        let mut patch = invalid;
        patch["id"] = json!(work);
        assert!(
            folder
                .media_record("media.json", saved["version"].as_str(), Some(patch))
                .is_err()
        );
    }
    assert_eq!(folder.media_record("media.json", None, None)?, saved);
    let position = json!({
        "work":work,"device":reader,"hash":"a".repeat(64),
        "chapter":"book.cbz","page":0,"scroll":0,"time":1,"member":"01.jpg"
    });
    for (key, invalid) in [
        ("hash", "A".repeat(64)),
        ("member", ".RustSync/cache".into()),
        ("chapter", "dir/../file".into()),
    ] {
        let mut value = position.clone();
        value[key] = json!(invalid);
        assert!(
            folder
                .reading_position(work, reader, None, Some(serde_json::from_value(value)?))
                .is_err()
        );
    }
    assert_eq!(
        folder.reading_position(work, reader, None, None)?,
        json!({"version":null,"data":null})
    );
    Ok(())
}

#[tokio::test]
async fn media_batch_is_path_scoped_and_validates_cached_versions() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (_device, folder) = device(tmp.path(), "batch")?;
    let path = "book.media.json";
    let body = br#"{"schemaVersion":1,"id":"563bcda0-0000-4000-8000-000000000000","title":"v1"}"#;
    fs::write(folder.directory.join(path), body)?;
    fs::write(folder.directory.join("bad.media.json"), "bad json")?;
    fs::write(
        folder.directory.join("too-big.media.json"),
        vec![b' '; 262145],
    )?;
    fs::create_dir(folder.directory.join("folder.media.json"))?;
    let key = folder.create_repository().await?;
    let paths = [
        path,
        "missing.media.json",
        "bad.media.json",
        "../media.json",
        "folder.media.json",
        "too-big.media.json",
        path,
    ]
    .map(str::to_owned);
    let batch = folder.media_records(&paths)?;
    let first = folder.media_record(path, None, None)?;
    assert_eq!(batch[0], first);
    assert_eq!(batch[6], first);
    assert_eq!(batch[1], json!({"version":null,"data":null}));
    assert!(batch[2..6].iter().all(|b| b["error"].is_string()));
    assert!(folder.media_records(&vec![path.to_owned(); 17]).is_err());
    // A cached parse must not conceal an uncommitted edit.
    fs::write(folder.directory.join(path), b"changed")?;
    assert!(folder.media_records(&paths[..1])?[0]["error"].is_string());
    fs::remove_file(folder.directory.join(path))?;
    Box::pin(folder.sync(&key, true, true)).await?;
    fs::write(folder.directory.join(path), body)?;
    Box::pin(folder.sync(&key, true, true)).await?;
    let recreated = folder.media_records(&paths[..1])?;
    assert_eq!(recreated[0]["data"], first["data"]);
    assert_ne!(recreated[0]["version"], first["version"]);
    // A single record must never deserialize unrelated event bodies.
    let db = rusqlite::Connection::open(folder.directory.join(".RustSync/index.sqlite3"))?;
    db.execute(
        "UPDATE member_events SET event=x'00' WHERE path='bad.media.json'",
        [],
    )?;
    assert_eq!(folder.media_records(&paths[..1])?, recreated);
    Ok(())
}
