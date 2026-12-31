#![cfg(feature = "media-library")]
use anyhow::Result;
use rustsync::{FolderReplica, ReadingPosition, Receiver, ShareCodeKind};
use serde_json::json;
use std::fs;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_devices_keep_separate_positions_and_detect_metadata_conflicts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let device = |name: &str| -> Result<_> {
        let d = Receiver::open_device(&tmp.path().join(name))?;
        let root = tmp.path().join(format!("{name}-files"));
        fs::create_dir_all(&root)?;
        let f = FolderReplica::open(&d, &root)?;
        f.initialize_files()?;
        Ok((d, f))
    };
    let (a, fa) = device("a")?;
    let (b, fb) = device("b")?;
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
