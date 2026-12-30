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
