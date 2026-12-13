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
