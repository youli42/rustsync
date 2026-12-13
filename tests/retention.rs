use rustsync::{FolderReplica, Receiver, StorageOptions, blocks};
use std::{fs, path::Path};

fn folder(root: &Path) -> anyhow::Result<FolderReplica> {
    let device = Receiver::open(&root.join("state"))?;
    let dir = root.join("docs");
    fs::create_dir(&dir)?;
    FolderReplica::open(&device, &dir)
}

#[tokio::test]
async fn limits_cover_unchanged_and_deleted_files_and_age_starts_on_replacement()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let repo = folder(temp.path())?;
    let options = StorageOptions {
        block_store: true,
        history_limit: 3,
        history_days: 7,
        ..Default::default()
    };
    repo.set_storage_options(options)?;
    let dir = &repo.directory;
    fs::write(dir.join("doc"), "first")?;
    fs::write(dir.join("other"), "first")?;
    let pairing = repo.create_repository().await?;
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3"))?;
    db.execute("UPDATE versions SET recorded=1", [])?;
    for value in ["second", "third"] {
        fs::write(dir.join("doc"), value)?;
        repo.sync(&pairing, true, true).await?;
    }
    let stats = blocks::inspect(dir)?;
    assert_eq!(stats.history_count, 2);
    assert_eq!(stats.blocks, 3);
    repo.set_storage_options(StorageOptions {
        history_limit: 1,
        ..options
    })?;
    assert_eq!(blocks::inspect(dir)?.history_count, 1);
    assert_eq!(blocks::inspect(dir)?.blocks, 3);
    db.execute("UPDATE history_since SET retired_ms=1", [])?;
    repo.sync(&pairing, true, false).await?;
    assert_eq!(blocks::inspect(dir)?.history_count, 0);
    assert_eq!(blocks::inspect(dir)?.blocks, 2);
    repo.delete_everywhere(
        "doc",
        &std::collections::BTreeMap::from([(
            "doc".into(),
            blake3::hash(b"third").to_hex().to_string(),
        )]),
    )
    .await?;
    assert_eq!(blocks::inspect(dir)?.history_count, 1);
    repo.set_storage_options(StorageOptions {
        block_store: false,
        history_limit: 0,
        ..options
    })?;
    assert_eq!(blocks::inspect(dir)?.history_count, 1);
    repo.set_storage_options(StorageOptions {
        history_limit: 0,
        ..options
    })?;
    // Manual trash retention is independent of automatic history expiry.
    assert_eq!(blocks::inspect(dir)?.blocks, 2);
    let deleted = rustsync::snapshots::list(dir, true, None)?.items.remove(0);
    assert_eq!(deleted.first_path, "doc");
    assert!(!dir.join(".RustSync/backup").exists());
    let restored = rustsync::snapshots::recover(dir, deleted.id)?;
    assert_eq!(fs::read(dir.join(restored).join("doc"))?, b"third");
    rustsync::snapshots::remove(dir, deleted.id)?;
    assert_eq!(blocks::inspect(dir)?.blocks, 1);
    assert_eq!(blocks::inspect(dir)?.history_count, 0);
    assert!(
        repo.set_storage_options(StorageOptions {
            history_days: 3651,
            ..options
        })
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn verify_and_restore_shared_blocks_after_the_other_reference_is_deleted()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let repo = folder(temp.path())?;
    let dir = &repo.directory;
    assert_eq!(blocks::verify(dir)?.versions, 0);
    assert!(!dir.join(".RustSync/blocks.sqlite3").exists());
    repo.set_storage_options(StorageOptions {
        block_store: true,
        history_limit: 3,
        ..Default::default()
    })?;
    let mut bytes = vec![0; 1024 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut bytes);
    fs::write(dir.join("a"), &bytes)?;
    fs::write(dir.join("b"), &bytes)?;
    let pairing = repo.create_repository().await?;
    let initial = blocks::verify(dir)?;
    assert_eq!(
        (initial.versions, initial.damaged, initial.orphan_blocks),
        (2, 0, 0)
    );
    assert_eq!(blocks::inspect(dir)?.stored_bytes, bytes.len() as i64);
    repo.delete_everywhere(
        "a",
        &std::collections::BTreeMap::from([(
            "a".into(),
            blake3::hash(&bytes).to_hex().to_string(),
        )]),
    )
    .await?;
    let old = blocks::history_page(dir, None)?.versions.remove(0);
    blocks::remove_history(dir, old.id)?;
    assert_eq!(blocks::verify(dir)?.blocks, initial.blocks);
    fs::write(dir.join("b"), "new")?;
    repo.sync(&pairing, true, true).await?;
    let original = blocks::history_page(dir, None)?.versions.remove(0);
    blocks::restore(dir, original.id)?;
    assert_eq!(fs::read(dir.join("b"))?, bytes);
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3"))?;
    db.execute(
        "UPDATE parts SET seq=seq+10000 WHERE version=?1",
        [original.id],
    )?;
    let report = blocks::verify(dir)?;
    assert_eq!(report.damaged, 1);
    assert!(report.issues[0].contains("序号"));
    db.execute(
        "UPDATE parts SET seq=seq-10000 WHERE version=?1",
        [original.id],
    )?;
    db.execute("UPDATE blocks SET data=zeroblob(length(data)) WHERE hash IN (SELECT hash FROM parts WHERE version=?1 LIMIT 1)",[original.id])?;
    let report = blocks::verify(dir)?;
    assert_eq!(report.damaged, 2);
    assert!(report.issues[0].contains("历史版本"));
    assert_eq!(fs::read(dir.join("b"))?, bytes);
    assert_eq!(blocks::verify(dir)?.damaged, 2);
    Ok(())
}

#[tokio::test]
async fn history_cursor_reaches_old_versions_without_repeating_new_entries() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let repo = folder(tmp.path())?;
    repo.set_storage_options(StorageOptions {
        block_store: true,
        history_limit: 1000,
        ..Default::default()
    })?;
    let dir = &repo.directory;
    fs::write(dir.join("doc"), "now")?;
    repo.create_repository().await?;
    let db = rusqlite::Connection::open(dir.join(".RustSync/blocks.sqlite3"))?;
    db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<505)
        INSERT INTO versions(path, hash,size,recorded,current) SELECT 'doc',?1,0,i,0 FROM n",
        [blake3::hash(b"").to_hex().to_string()],
    )?;
    let mut page = blocks::history_page(dir, None)?;
    assert_eq!(page.history_count, 505);
    let mut ids = Vec::new();
    db.execute("INSERT INTO versions(path,hash,size,recorded,current) SELECT path,hash,size,recorded,0 FROM versions WHERE id=2",[])?;
    loop {
        for v in page.versions {
            assert!(!v.current);
            ids.push(v.id);
        }
        let Some(cursor) = page.next_before else {
            break;
        };
        page = blocks::history_page(dir, Some(cursor))?;
    }
    assert_eq!(ids, (2..=506).rev().collect::<Vec<_>>());
    Ok(())
}

#[tokio::test]
async fn batch_pin_is_atomic_and_survives_a_late_download() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let device = Receiver::open(&temp.path().join("state"))?;
    let dir = temp.path().join("share");
    fs::create_dir_all(dir.join("folder"))?;
    fs::write(dir.join("folder/a"), "same")?;
    fs::write(dir.join("folder/b"), "same")?;
    fs::write(dir.join("other"), "same")?;
    let repo = FolderReplica::open(&device, &dir)?;
    let pairing = repo.create_repository().await?;
    repo.set_policy("folder/a", rustsync::Availability::Online)?;
    assert!(
        repo.pin_paths(vec!["folder".into(), "stale".into()])
            .is_err()
    );
    assert!(repo.index()?.unwrap().files.iter().all(|f| !f.pinned));
    repo.pin_paths(vec!["folder/a".into(), "folder".into()])?;
    repo.keep_download("folder/a")?;
    fs::write(dir.join("folder/c"), "new")?;
    repo.sync(&pairing, true, true).await?;
    let index = repo.index()?.unwrap();
    assert_eq!(index.files.len(), 4);
    for file in index.files {
        assert_eq!(file.pinned, file.path.starts_with("folder/"));
    }
    Ok(())
}
