use super::*;
use std::{
    fs,
    io::{self, Seek},
    path::PathBuf,
};

// A manifest rollback cannot undo a rename. Keep the hashes outside SQLite
// until a subsequent writer has checked which files actually became live.
#[derive(Default)]
pub(crate) struct BlockStore {
    journal: Option<(File, PathBuf)>,
    synced: std::collections::BTreeSet<PathBuf>,
}

impl BlockStore {
    fn record(&mut self, db: &Connection, hash: &str) -> Result<&Path> {
        if self.journal.is_none() {
            let root = plain::checked_dir(&plain::state(db)?, "block-staging")?;
            let journal = tempfile::Builder::new()
                .rand_bytes(12)
                .prefix("publish-")
                .tempfile_in(&root)?;
            self.journal = Some((journal.keep()?.0, root));
        }
        let (log, root) = self.journal.as_mut().unwrap();
        log.write_all(hash.as_bytes())?;
        log.sync_data()?;
        Ok(root)
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_SYNC: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn fail_next_sync(dir: &Path) {
    FAIL_SYNC.with(|slot| *slot.borrow_mut() = Some(dir.to_owned()));
}

pub(super) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_SYNC.with(|slot| slot.borrow_mut().take_if(|p| p == dir).is_some()) {
        return Err(io::Error::other("injected shard sync failure"));
    }
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

// A readable manifest may reference a repair whose rename succeeded but
// whose directory sync failed. Re-establish durability before retiring a source.
pub(crate) fn sync_manifest(db: &Connection, query: &str, key: impl rusqlite::ToSql) -> Result<()> {
    #[cfg(any(unix, test))]
    {
        let mut seen = std::collections::BTreeSet::new();
        let mut stmt = db.prepare_cached(query)?;
        for hash in stmt.query_map([key], |r| r.get::<_, String>(0))? {
            let hash = hash?;
            catalog::validate_hash(&hash)?;
            if pack::present(db, &hash)? {
                continue;
            }
            if seen.insert([hash.as_bytes()[0], hash.as_bytes()[1]]) {
                let file = path(db, &hash, false)?;
                sync_dir(file.parent().unwrap())?;
            }
        }
    }
    #[cfg(not(any(unix, test)))]
    let _ = (db, query, key);
    Ok(())
}

fn path(db: &Connection, hash: &str, create: bool) -> Result<PathBuf> {
    block_path(db, hash, create, sync_dir)
}

fn block_path(
    db: &Connection,
    hash: &str,
    create: bool,
    sync_parent: impl Fn(&Path) -> io::Result<()>,
) -> Result<PathBuf> {
    catalog::validate_hash(hash)?;
    let mut dir = plain::state(db)?;
    for name in ["blocks", &hash[..2]] {
        dir.push(name);
        if create && !dir.try_exists()? {
            fs::create_dir(&dir)?;
            // Persist each new link before publishing anything beneath it.
            if let Err(error) = sync_parent(dir.parent().unwrap()) {
                let _ = fs::remove_dir(&dir);
                return Err(error.into());
            }
        }
        ensure!(
            dir.symlink_metadata()?.is_dir() && dir.canonicalize()? == dir,
            "分块目录已重定向"
        );
    }
    Ok(dir.join(&hash[2..]))
}

fn verified(file: &mut File, hash: &str, size: usize) -> Result<Vec<u8>> {
    ensure!((1..=262144).contains(&size), "数据块长度异常");
    let mut bytes = Vec::with_capacity(size);
    file.take(size as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() == size && blake3::hash(&bytes).to_hex().as_str() == hash,
        "数据块校验失败"
    );
    Ok(bytes)
}

impl BlockStore {
    pub(crate) fn read(db: &Connection, hash: &str, size: u32) -> Result<Vec<u8>> {
        let _read = crate::measure::start("block_read").bytes(size as u64);
        catalog::validate_hash(hash)?;
        if let Some(data) = pack::read(db, hash, size)? {
            return Ok(data);
        }
        let file = path(db, hash, false)?;
        ensure!(file.symlink_metadata()?.is_file(), "数据块路径异常");
        verified(&mut File::open(file)?, hash, size as usize)
    }

    /// 批量下载按事务发布，调用者提交引用之前不会跨网络等待。
    pub(crate) fn publish_batch(db: &Connection, items: &[(&str, &[u8])]) -> Result<()> {
        pack::publish(db, items)
    }

    pub(crate) fn compact(db: &mut Connection) -> Result<bool> {
        pack::compact(db)
    }

    // 单块发布兼容旧仓库，并保留已打包块的索引路径。
    pub(crate) fn publish(&mut self, db: &Connection, hash: &str, bytes: &[u8]) -> Result<()> {
        let _write = crate::measure::start("block_publish").bytes(bytes.len() as u64);
        if pack::present(db, hash)? {
            if pack::read(db, hash, bytes.len() as u32).is_ok() {
                return Ok(());
            }
            return pack::publish(db, &[(hash, bytes)]);
        }
        self.publish_with(db, hash, bytes, sync_dir)
    }

    fn publish_with(
        &mut self,
        db: &Connection,
        hash: &str,
        bytes: &[u8],
        sync_shard: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<()> {
        ensure!(!db.is_autocommit(), "写入分块需要事务");
        let file = path(db, hash, true)?;
        let shard = file.parent().unwrap();
        match file.symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_file(), "数据块路径异常");
                if verified(&mut File::open(&file)?, hash, bytes.len()).is_ok() {
                    // A previous publish may have renamed the file but failed
                    // to persist the directory entry before rolling back.
                    if !self.synced.contains(shard) {
                        sync_shard(shard)?;
                        self.synced.insert(shard.to_owned());
                    }
                    return Ok(());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let root = self.record(db, hash)?;
        let mut temp = tempfile::Builder::new()
            .rand_bytes(12)
            .prefix("writing-")
            .tempfile_in(root)?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        temp.rewind()?;
        verified(temp.as_file_mut(), hash, bytes.len())?;
        temp.persist(&file)?;
        // A new directory entry invalidates the previous barrier, even
        // when the caller retries this batch after a failed sync.
        self.synced.remove(shard);
        sync_shard(shard)?;
        self.synced.insert(shard.to_owned());
        Ok(())
    }
}

// The queue survives a crash between metadata commit and unlink. Recheck
// ownership under a write lock in case another writer reclaimed a chunk.
pub(crate) fn cleanup(db: &Connection) -> Result<()> {
    cleanup_with(db, unlink)
}

fn cleanup_with(db: &Connection, remove: impl Fn(&Connection, &str) -> Result<()>) -> Result<()> {
    // A locked file must not make a committed snapshot deletion look like a
    // failure. Keep the durable work item for another open and continue GC.
    let try_remove = |tx: &Connection, hash: &str| -> Result<bool> {
        match remove(tx, hash) {
            Ok(()) => Ok(true),
            Err(e) if e.is::<io::Error>() => {
                eprintln!("分块清理延后 {hash} · {e}");
                Ok(false)
            }
            Err(e) => Err(e),
        }
    };
    let root = plain::state(db)?.join("block-staging");
    let pending = if root.try_exists()? {
        ensure!(
            root.symlink_metadata()?.is_dir() && root.canonicalize()? == root,
            "分块目录已重定向"
        );
        fs::read_dir(&root)?
            .filter_map(|entry| match entry {
                Ok(e) if is_pending(&e.file_name().to_string_lossy()) => Some(Ok(e.path())),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            })
            .collect::<io::Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    if pending.is_empty()
        && !db.query_row("SELECT EXISTS(SELECT 1 FROM expired_blocks)", [], |r| {
            r.get::<_, bool>(0)
        })?
    {
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let clean_item = |item: &Path| -> Result<()> {
        let meta = item.symlink_metadata()?;
        ensure!(meta.is_file(), "分块暂存路径异常");
        let mut complete = true;
        let name = item.file_name().unwrap().to_string_lossy();
        if pack::valid_name(&name) {
            pack::recover(&tx, &name)?;
        }
        if item
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("publish-")
        {
            let mut reader = io::BufReader::new(File::open(item)?);
            let mut buf = [0; 64];
            let mut exists = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM blocks WHERE hash=?1) OR EXISTS(SELECT 1 FROM incoming WHERE hash=?1) OR EXISTS(SELECT 1 FROM parts WHERE hash=?1) OR EXISTS(SELECT 1 FROM object_parts WHERE chunk=?1)")?;
            loop {
                match reader.read_exact(&mut buf) {
                    Ok(()) => (),
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e.into()),
                }
                let hash = std::str::from_utf8(&buf)?;
                if !exists.query_row([hash], |r| r.get::<_, bool>(0))? {
                    complete &= try_remove(&tx, hash)?;
                }
            }
        }
        if complete {
            fs::remove_file(item)?;
        }
        Ok(())
    };
    for item in pending {
        // A busy journal remains intact. Replay rechecks live references
        // even when some records were processed before a read error.
        if let Err(error) = clean_item(&item) {
            let Some(io) = error.downcast_ref::<io::Error>() else {
                return Err(error);
            };
            if io.kind() != io::ErrorKind::NotFound {
                eprintln!("分块暂存清理延后 · {} · {error}", item.display());
            }
        }
    }
    let mut deferred = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT hash FROM expired_blocks e WHERE NOT EXISTS (SELECT 1 FROM blocks WHERE hash=e.hash)
            AND NOT EXISTS (SELECT 1 FROM incoming WHERE hash=e.hash) AND NOT EXISTS(SELECT 1 FROM parts WHERE hash=e.hash) AND NOT EXISTS(SELECT 1 FROM object_parts WHERE chunk=e.hash)",
        )?;
        for hash in stmt.query_map([], |r| r.get::<_, String>(0))? {
            let hash = hash?;
            if !try_remove(&tx, &hash)? {
                deferred.push(hash);
            }
        }
    }
    tx.execute("DELETE FROM expired_blocks", [])?;
    for hash in deferred {
        tx.execute("INSERT INTO expired_blocks(hash) VALUES(?1)", [hash])?;
    }
    tx.commit()?;
    Ok(())
}

fn is_pending(name: &str) -> bool {
    pack::valid_name(name)
        || name
            .strip_prefix("publish-")
            .or_else(|| name.strip_prefix("writing-"))
            .is_some_and(|suffix| {
                suffix.len() == 12 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            })
}

fn unlink(db: &Connection, hash: &str) -> Result<()> {
    db.execute("DELETE FROM pack_index WHERE hash=?1", [hash])?;
    let result = path(db, hash, false).and_then(|p| Ok(fs::remove_file(p)?));
    match result {
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(())
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_sync_cost_scales_with_shards_not_chunk_count() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = open(dir.path())?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let parts = [[1u8; 16384], [2u8; 16384]];
        let hashes = parts.each_ref().map(|data| blake3::hash(data).to_string());
        assert_ne!(&hashes[0][..2], &hashes[1][..2]);
        for i in 0..2 {
            BlockStore::default().publish(&tx, &hashes[i], &parts[i])?;
        }
        let calls = std::cell::Cell::new(0);
        let count = |dir: &Path| {
            calls.set(calls.get() + 1);
            sync_dir(dir)
        };
        let mut batch = BlockStore::default();
        for i in 0..512 {
            batch.publish_with(&tx, &hashes[i % 2], &parts[i % 2], count)?;
        }
        assert_eq!(calls.get(), 2);
        let file = path(&tx, &hashes[0], false)?;
        fs::remove_file(file)?;
        assert!(
            batch
                .publish_with(&tx, &hashes[0], &parts[0], |_| Err(io::Error::other(
                    "failed sync"
                )))
                .is_err()
        );
        batch.publish_with(&tx, &hashes[0], &parts[0], count)?;
        assert_eq!(calls.get(), 3);
        BlockStore::default().publish_with(&tx, &hashes[0], &parts[0], count)?;
        assert_eq!(calls.get(), 4);
        Ok(())
    }

    #[test]
    fn same_head_retries_shard_sync_after_repair() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = open(dir.path())?;
        let source = dir.path().join("source");
        fs::write(&source, b"payload")?;
        let entry = FileEntry {
            path: "file".into(),
            size: 7,
            hash: blake3::hash(b"payload").to_string(),
            preview_hash: None,
            times: None,
            scan: None,
        };
        record(&mut db, &entry, File::open(&source)?, 1)?;
        let file = path(&db, &entry.hash, false)?;
        fs::remove_file(&file)?;
        for _ in 0..2 {
            fail_next_sync(file.parent().unwrap());
            let err = record(&mut db, &entry, File::open(&source)?, 1).unwrap_err();
            assert!(format!("{err:#}").contains("injected shard sync failure"));
            assert_eq!(fs::read(&file)?, b"payload");
        }
        record(&mut db, &entry, File::open(&source)?, 1)?;
        verify_packed_head(&db, &entry)
    }

    #[test]
    fn retry_syncs_repaired_chunk_after_rename_failure_boundary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = open(dir.path())?;
        let hash = blake3::hash(b"payload").to_string();
        db.execute("INSERT INTO blocks VALUES(?1,7)", [&hash])?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let fail = |_: &Path| Err(io::Error::other("shard sync failed"));
        assert!(
            BlockStore::default()
                .publish_with(&tx, &hash, b"payload", fail)
                .is_err()
        );
        tx.rollback()?;
        cleanup(&db)?;
        assert_eq!(BlockStore::read(&db, &hash, 7)?, b"payload");
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        assert!(
            BlockStore::default()
                .publish_with(&tx, &hash, b"payload", fail)
                .is_err()
        );
        BlockStore::default().publish(&tx, &hash, b"payload")?;
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn rollback_and_pending_transfer_respect_shared_chunks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = open(dir.path())?;
        let hash = blake3::hash(b"payload").to_string();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        BlockStore::default().publish(&tx, &hash, b"payload")?;
        let chunk = path(&tx, &hash, false)?;
        tx.rollback()?;
        assert!(chunk.exists());
        drop(db);
        let mut db = open(dir.path())?;
        assert!(!chunk.exists());
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        BlockStore::default().publish(&tx, &hash, b"payload")?;
        tx.execute("INSERT INTO blocks VALUES(?1,7)", [&hash])?;
        tx.execute(
            "INSERT INTO incoming(target,hash,size) VALUES('target',?1,7)",
            [&hash],
        )?;
        gc(&tx)?;
        tx.commit()?;
        cleanup(&db)?;
        assert_eq!(BlockStore::read(&db, &hash, 7)?, b"payload");
        db.execute("DELETE FROM incoming", [])?;
        cleanup(&db)?;
        assert!(!chunk.exists());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn locked_publish_journal_does_not_block_open_or_other_cleanup() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir()?;
        let mut db = open(dir.path())?;
        let [live, orphan, other] = [b"a", b"b", b"c"].map(|data| blake3::hash(data).to_string());
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut batch = BlockStore::default();
        batch.publish(&tx, &live, b"a")?;
        batch.publish(&tx, &orphan, b"b")?;
        tx.execute("INSERT INTO blocks VALUES(?1,1)", [&live])?;
        tx.commit()?;
        drop(batch);
        let journal = fs::read_dir(plain::state(&db)?.join("block-staging"))?
            .next()
            .unwrap()?
            .path();
        let guard = File::options().read(true).share_mode(0).open(&journal)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        BlockStore::default().publish(&tx, &other, b"c")?;
        tx.rollback()?;
        drop(db);
        let db = open(dir.path())?;
        assert_eq!(BlockStore::read(&db, &live, 1)?, b"a");
        assert!(path(&db, &orphan, false)?.exists());
        assert!(!path(&db, &other, false)?.exists());
        drop((guard, db));
        let db = open(dir.path())?;
        assert!(!journal.exists());
        assert!(!path(&db, &orphan, false)?.exists());
        assert_eq!(BlockStore::read(&db, &live, 1)?, b"a");
        Ok(())
    }

    #[test]
    fn locked_chunk_is_retried_without_blocking_other_versions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = open(dir.path())?;
        let [locked, expired, live] = [b"a", b"b", b"c"].map(|data| blake3::hash(data).to_string());
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (hash, data) in [(&locked, b"a"), (&expired, b"b"), (&live, b"c")] {
            BlockStore::default().publish(&tx, hash, data)?;
            tx.execute("INSERT INTO blocks VALUES(?1,1)", [hash])?;
        }
        tx.commit()?;
        cleanup(&db)?;
        db.execute("DELETE FROM blocks WHERE hash<>?1", [&live])?;
        cleanup_with(&db, |tx, hash| {
            if hash == locked {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
            }
            unlink(tx, hash)
        })?;
        let file = path(&db, &locked, false)?;
        assert!(file.exists() && !path(&db, &expired, false)?.exists());
        assert_eq!(
            db.query_row("SELECT hash FROM expired_blocks", [], |row| row
                .get::<_, String>(0))?,
            locked
        );
        assert_eq!(BlockStore::read(&db, &live, 1)?, b"c");
        drop(db);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _guard = File::options().read(true).share_mode(0).open(&file)?;
            let busy = open(dir.path())?;
            assert_eq!(BlockStore::read(&busy, &live, 1)?, b"c");
            assert!(file.exists());
        }
        let db = open(dir.path())?;
        assert!(!file.exists());
        assert_eq!(BlockStore::read(&db, &live, 1)?, b"c");
        Ok(())
    }

    #[test]
    fn new_shards_require_durable_parent_entries() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = open(tmp.path())?;
        let state = plain::state(&db)?;
        let hash = blake3::hash(b"payload").to_string();
        for parent in [&state, &state.join("blocks")] {
            let error = block_path(&db, &hash, true, |dir| {
                if dir == parent {
                    Err(io::Error::other("injected directory sync failure"))
                } else {
                    sync_dir(dir)
                }
            })
            .unwrap_err();
            assert!(error.to_string().contains("injected"));
            assert!(!state.join("blocks").join(&hash[..2]).exists());
        }
        let file = path(&db, &hash, true)?;
        assert!(file.parent().unwrap().is_dir());
        Ok(())
    }

    #[test]
    fn bad_write_cannot_replace_verified_content() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = open(dir.path())?;
        let hash = blake3::hash(b"payload").to_string();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut batch = BlockStore::default();
        assert!(batch.publish(&tx, &hash, b"bad").is_err());
        assert!(!path(&tx, &hash, false)?.exists());
        batch.publish(&tx, &hash, b"payload")?;
        assert!(batch.publish(&tx, &hash, b"bad").is_err());
        assert_eq!(BlockStore::read(&tx, &hash, 7)?, b"payload");
        assert!(BlockStore::read(&tx, "../outside", 7).is_err());
        Ok(())
    }

    #[test]
    fn old_blob_store_is_left_untouched() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Connection::open(dir.path().join("blocks.sqlite3"))?;
        db.execute_batch(
            "CREATE TABLE blocks(hash TEXT PRIMARY KEY,data BLOB NOT NULL);
            INSERT INTO blocks VALUES('old',x'ff');",
        )?;
        assert!(open(dir.path()).is_err());
        assert!(!db.table_exists(None, "versions")?);
        assert_eq!(
            db.query_row("SELECT data FROM blocks", [], |r| r.get::<_, Vec<u8>>(0))?,
            [255]
        );
        Ok(())
    }
}
