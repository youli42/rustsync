use super::*;

const BATCH: usize = 24;

#[derive(Default)]
struct Pass {
    locked: Option<Duration>,
    blocks: Option<Connection>,
    // Only reuse on the same connection until an external commit. This
    // collector itself never edits member_view or storage preferences.
    pending: Option<(i64, BTreeSet<String>)>,
}

fn aged(path: &Path) -> Option<u64> {
    let meta = path.symlink_metadata().ok()?;
    (meta.is_file() && meta.modified().ok()?.elapsed().ok()? >= GARBAGE_GRACE).then_some(meta.len())
}

fn data_version(db: &Connection) -> Result<i64> {
    Ok(db.pragma_query_value(None, "data_version", |row| row.get(0))?)
}

// Deduplicate overlapping sweeps in this process. Other processes are
// still protected by SQLite transactions and the final reference checks.
static ACTIVE: std::sync::Mutex<BTreeSet<PathBuf>> = std::sync::Mutex::new(BTreeSet::new());
struct Sweep(PathBuf);
impl Drop for Sweep {
    fn drop(&mut self) {
        ACTIVE.lock().unwrap().remove(&self.0);
    }
}

impl Catalog {
    // 等待后台任务完成，避免同步 API 返回后仍有清理线程持有临时目录或数据库。
    pub async fn collect_in_background(state: &Path) -> Result<u64> {
        let state = state.to_owned();
        tokio::task::spawn_blocking(move || {
            let freed = Self::open(&state)?.collect_garbage(&state)?;
            if state.join("blocks.sqlite3").is_file() {
                let mut db = crate::blocks::open(&state)?;
                if let Err(error) = crate::blocks::BlockStore::compact(&mut db) {
                    eprintln!("容器整理延后：{error:#}");
                }
            }
            Ok(freed)
        })
        .await?
    }

    pub fn collect_garbage(&mut self, state: &Path) -> Result<u64> {
        let key = state.canonicalize()?;
        if !ACTIVE.lock().unwrap().insert(key.clone()) {
            return Ok(0);
        }
        let _sweep = Sweep(key);
        let mut freed = 0;
        for (name, suffix) in [("cache", ""), ("previews", ".jpg")] {
            let directory = state.join(name);
            if !directory.try_exists()? || !directory.symlink_metadata()?.is_dir() {
                continue;
            }
            let mut batch = Vec::new();
            let mut pass = Pass::default();
            // Start conservatively on unknown disks. Adapt only to time under
            // the write lock, excluding verification and competing writers.
            let mut limit = 12;

            for entry in fs::read_dir(&directory)?.flatten() {
                let name = entry.file_name();
                let Some(hash) = name.to_str().and_then(|s| s.strip_suffix(suffix)) else {
                    continue;
                };
                // Windows already returned size and timestamps with the directory entry.
                // Re-read live metadata under the locks before unlinking.
                if validate_hash(hash).is_err()
                    || !entry.metadata().is_ok_and(|m| {
                        m.is_file()
                            && m.modified()
                                .ok()
                                .and_then(|t| t.elapsed().ok())
                                .is_some_and(|age| age >= GARBAGE_GRACE)
                    })
                {
                    continue;
                }
                batch.push(hash.to_owned());
                if batch.len() == limit {
                    freed += self.reclaim(state, &directory, suffix, &batch, &mut pass)?;
                    batch.clear();
                    limit = match pass.locked.take().map(|d| d.as_millis()) {
                        Some(0..=3) => (limit * 2).min(BATCH),
                        Some(9..) => (limit / 2).max(10),
                        _ => limit,
                    };
                    // A yielding collector may immediately re-acquire the lock while
                    // competing SQLite writers are asleep in their busy handler.
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            if !batch.is_empty() {
                freed += self.reclaim(state, &directory, suffix, &batch, &mut pass)?;
            }
        }
        Ok(freed)
    }

    fn reclaim(
        &mut self,
        state: &Path,
        dir: &Path,
        suffix: &str,
        batch: &[String],
        pass: &mut Pass,
    ) -> Result<u64> {
        // A writer can invalidate the scan or take the block DB even during
        // the initial reads. Drop both transactions before retrying once.
        for attempt in 0..2 {
            match self.try_reclaim(state, dir, suffix, batch, pass) {
                Ok(Some(freed)) => return Ok(freed),
                Ok(None) => (),
                Err(error)
                    if error
                        .downcast_ref::<rusqlite::Error>()
                        .and_then(rusqlite::Error::sqlite_error_code)
                        == Some(rusqlite::ErrorCode::DatabaseBusy) => {}
                Err(error) => return Err(error),
            }
            if attempt == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(0)
    }

    fn try_reclaim(
        &mut self,
        state: &Path,
        dir: &Path,
        suffix: &str,
        batch: &[String],
        pass: &mut Pass,
    ) -> Result<Option<u64>> {
        let version = data_version(&self.0)?;
        let config = self.storage_config()?;
        if config.rebuilding.is_some() {
            return Ok(Some(0));
        }
        let bodies = suffix.is_empty();
        if bodies && pass.blocks.is_none() && state.join("blocks.sqlite3").is_file() {
            let db = crate::blocks::open(state)?;
            db.busy_timeout(Duration::ZERO)?;
            pass.blocks = Some(db);
        }
        let blocks = &mut pass.blocks;
        // 不能只凭版本表中的一行销毁最后一份完整缓存。磁盘核验在写事务外进行。
        let block_version = blocks.as_ref().map(data_version).transpose()?;
        let mut verified = BTreeSet::new();
        if config.options.block_store
            && let Some(db) = blocks.as_ref()
        {
            // Only a live file can require proof of an alternate copy.
            // This is a prefilter. Recheck the actual references below.
            let live = self.0.prepare_cached(
                "SELECT DISTINCT hash FROM files WHERE hash IN (SELECT value FROM json_each(?1))"
            )?.query_map([serde_json::to_string(batch)?], |row|row.get::<_,String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if !live.is_empty() {
                let mut head = db.prepare_cached(
                    "SELECT id FROM versions WHERE current=1 AND hash=?1
                     AND NOT EXISTS(SELECT 1 FROM plain_versions WHERE version=id) LIMIT 1",
                )?;
                for hash in live {
                    if let Some(id) = head
                        .query_row([&hash], |row| row.get::<_, i64>(0))
                        .optional()?
                        && crate::blocks::read_version(db, id, std::io::sink()).is_ok()
                    {
                        verified.insert(hash);
                    }
                }
            }
        }
        if pass.pending.as_ref().is_none_or(|(v, _)| *v != version) {
            let hashes = if bodies && config.options.block_store {
                Self::read_view(&self.0)?
                    .pending
                    .into_values()
                    .filter(|change| change.needs_upload())
                    .filter_map(|change| change.file.map(|entry| entry.hash))
                    .collect()
            } else {
                BTreeSet::new()
            };
            pass.pending = Some((version, hashes));
        }
        let pending = &pass.pending.as_ref().unwrap().1;
        // 数据版本在扫描和获取写锁间变化时，留到下一批次重新评估。避免双库锁顺序等待。
        let wait = crate::measure::start("gc_wait");
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        drop(wait);
        let acquired = Instant::now();
        let _lock = crate::measure::start("gc_locked");
        if data_version(&tx)? != version || !dir.symlink_metadata()?.is_dir() {
            return Ok(None);
        }
        let block_tx = match blocks.as_mut() {
            Some(db) => Some(db.transaction_with_behavior(TransactionBehavior::Immediate)?),
            None if bodies && state.join("blocks.sqlite3").is_file() => return Ok(None),
            None => None,
        };
        if let Some(db) = &block_tx
            && Some(data_version(db)?) != block_version
        {
            return Ok(None);
        }
        let mut freed = 0;
        // One query per database and batch, with both write locks still held.
        let candidates = serde_json::to_string(batch)?;
        let mut protected = BTreeSet::new();
        if bodies {
            let mut refs = tx.prepare_cached(
                "SELECT value,
                   EXISTS(SELECT 1 FROM replica_holds WHERE hash=j.value)
                   OR EXISTS(SELECT 1 FROM delta_bases WHERE hash=j.value),
                   EXISTS(SELECT 1 FROM files f WHERE f.hash=j.value AND NOT EXISTS(
                     SELECT 1 FROM released_files r WHERE r.path=f.path AND r.hash=f.hash))
                 FROM json_each(?1) j",
            )?;
            let mut rows = refs.query([&candidates])?;
            while let Some(row) = rows.next()? {
                let hash: String = row.get(0)?;
                if row.get::<_, bool>(1)? || (row.get::<_, bool>(2)? && !verified.contains(&hash)) {
                    protected.insert(hash);
                }
            }
            if let Some(db) = &block_tx {
                let mut plain = db.prepare_cached(
                    "SELECT DISTINCT hash FROM versions JOIN plain_versions ON version=id
                     WHERE name IS NULL AND hash IN (SELECT value FROM json_each(?1))",
                )?;
                for hash in plain.query_map([&candidates], |row| row.get::<_, String>(0))? {
                    protected.insert(hash?);
                }
            }
        } else {
            let mut previews = tx.prepare_cached(
                "SELECT DISTINCT hash FROM file_previews WHERE hash IN (SELECT value FROM json_each(?1))"
            )?;
            for hash in previews.query_map([&candidates], |row| row.get::<_, String>(0))? {
                protected.insert(hash?);
            }
        }
        let mut deletions = Vec::new();
        for hash in batch {
            if protected.contains(hash) || pending.contains(hash) {
                continue;
            }
            let path = dir.join(format!("{hash}{suffix}"));
            if let Some(size) = aged(&path) {
                deletions.push((hash.clone(), path, size));
            }
        }
        drop(block_tx);
        tx.commit()?;
        pass.locked = Some(acquired.elapsed());
        for (hash, path, size) in deletions {
            let check = self
                .0
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let referenced = if suffix.is_empty() {
                check.prepare_cached("SELECT EXISTS(SELECT 1 FROM replica_holds WHERE hash=?1) OR EXISTS(SELECT 1 FROM delta_bases WHERE hash=?1) OR EXISTS(SELECT 1 FROM files f WHERE f.hash=?1 AND NOT EXISTS(SELECT 1 FROM released_files r WHERE r.path=f.path AND r.hash=f.hash))")?.query_row([&hash], |r| r.get::<_, bool>(0))?
            } else {
                check
                    .prepare_cached("SELECT EXISTS(SELECT 1 FROM file_previews WHERE hash=?1)")?
                    .query_row([&hash], |r| r.get::<_, bool>(0))?
            };
            check.commit()?;
            if !referenced && aged(&path).is_some() && fs::remove_file(&path).is_ok() {
                freed += size;
            }
        }
        Ok(Some(freed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "比较全程写锁与批量复核期间并发写入等待"]
    fn compare_gc_lock() -> Result<()> {
        for batches in [false, true] {
            let temp = tempfile::tempdir()?;
            let mut cat = Catalog::open(temp.path())?;
            let cache = temp.path().join("cache");
            fs::create_dir(&cache)?;
            for i in 0..512u32 {
                let path = cache.join(blake3::hash(&i.to_le_bytes()).to_string());
                let mut f = File::create(path)?;
                f.write_all(&[1; 64])?;
                f.set_modified(SystemTime::now() - 2 * GARBAGE_GRACE)?;
            }
            let other = Catalog::open(temp.path())?;
            let (stop, rx) = std::sync::mpsc::channel();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let ready = barrier.clone();
            let worker = std::thread::spawn(move || -> Result<Vec<u128>> {
                let mut waits = Vec::new();
                ready.wait();
                loop {
                    let now = Instant::now();
                    other.touch("other")?;
                    waits.push(now.elapsed().as_micros());
                    if rx.try_recv().is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(waits)
            });
            barrier.wait();
            let start = Instant::now();
            if batches {
                cat.collect_garbage(temp.path())?;
            } else {
                let tx = cat
                    .0
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                sweep_hashed(&cache, &Default::default(), None);
                tx.commit()?;
            }
            let elapsed = start.elapsed();
            stop.send(())?;
            let mut waits = worker.join().unwrap()?;
            waits.sort_unstable();
            let remaining = fs::read_dir(&cache)?.count();
            eprintln!(
                "batches={batches} elapsed={elapsed:?} writes={} p95_us={} max_us={} remaining={remaining}",
                waits.len(),
                waits[waits.len() * 95 / 100],
                waits.last().unwrap()
            );
            cat.collect_garbage(temp.path())?;
            assert_eq!(fs::read_dir(&cache)?.count(), 0);
        }
        Ok(())
    }

    #[test]
    fn recheck_references_after_scan() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut cat = Catalog::open(root.path())?;
        let cache = root.path().join("cache");
        fs::create_dir_all(&cache)?;
        let hash = blake3::hash(b"important").to_string();
        let path = cache.join(&hash);
        let f = File::create(&path)?;
        f.set_modified(SystemTime::now() - 2 * GARBAGE_GRACE)?;
        drop(f);
        let candidates = [hash.clone()];
        // The other connection has an uncommitted reference when the
        // candidate list is handed to the collector.
        let mut other = Catalog::open(root.path())?;
        let (ready, started) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || -> Result<()> {
            let tx = other
                .0
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("INSERT INTO files VALUES('doc',9,?1)", [hash])?;
            ready.send(())?;
            std::thread::sleep(Duration::from_millis(25));
            tx.commit()?;
            Ok(())
        });
        started.recv()?;
        cat.reclaim(root.path(), &cache, "", &candidates, &mut Pass::default())?;
        writer.join().unwrap()?;
        assert!(path.exists());
        cat.0.execute("DELETE FROM files", [])?;
        cat.collect_garbage(root.path())?;
        assert!(!path.exists());
        Ok(())
    }

    fn stale(cache: &Path, bytes: &[u8]) -> Result<String> {
        let hash = blake3::hash(bytes).to_string();
        let mut file = File::create(cache.join(&hash))?;
        file.write_all(bytes)?;
        file.set_modified(SystemTime::now() - 2 * GARBAGE_GRACE)?;
        Ok(hash)
    }

    #[test]
    fn interrupted_sweep_preserves_live_and_plain_history() -> Result<()> {
        const CHILD: &str = "RUSTSYNC_GC_TEST_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let state = Path::new(&root);
            let mut cat = Catalog::open(state)?;
            let cache = state.join("cache");
            let batch =
                [b"live".as_slice(), b"history", b"first"].map(|b| blake3::hash(b).to_string());
            // Simulate references committed by other writers after enumeration.
            Catalog::open(state)?
                .0
                .execute("INSERT INTO files VALUES('live',4,?1)", [&batch[0]])?;
            let db = crate::blocks::open(state)?;
            db.execute(
                "INSERT INTO versions(path,hash,size,recorded,current) VALUES('old',?1,7,1,0)",
                [&batch[1]],
            )?;
            db.execute(
                "INSERT INTO plain_versions VALUES(?1,NULL)",
                [db.last_insert_rowid()],
            )?;
            let mut pass = Pass::default();
            assert_eq!(cat.reclaim(state, &cache, "", &batch, &mut pass)?, 5);
            // Terminate between batches without running destructors.
            std::process::exit(71);
        }
        let root = tempfile::tempdir()?;
        let dir = root.path();
        fs::write(dir.join("doc"), b"snapshot")?;
        let snapshot = crate::snapshots::create(dir)?;
        let state = &dir.join(".RustSync");
        let cache = state.join("cache");
        fs::create_dir_all(&cache)?;
        let trash_hash = stale(&cache, b"trash")?;
        crate::snapshots::recycle_cached(
            state,
            &FileEntry {
                path: "deleted".into(),
                size: 5,
                hash: trash_hash.clone(),
                preview_hash: None,
                times: None,
                scan: None,
            },
        )?;
        let trash = crate::snapshots::list(dir, true, None)?.items[0].id;
        fs::remove_file(dir.join("doc"))?;
        let live = stale(&cache, b"live")?;
        let history = stale(&cache, b"history")?;
        let first = stale(&cache, b"first")?;
        let next = stale(&cache, b"next")?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "catalog::reclaim::tests::interrupted_sweep_preserves_live_and_plain_history",
            ])
            .env(CHILD, state)
            .status()?;
        assert_eq!(status.code(), Some(71));
        assert!(!cache.join(first).try_exists()?);
        assert!(cache.join(&next).try_exists()?);
        assert_eq!(Catalog::open(state)?.collect_garbage(state)?, 9);
        assert!(!cache.join(trash_hash).try_exists()?);
        for (id, name, body) in [(snapshot, "doc", "snapshot"), (trash, "deleted", "trash")] {
            let restored = dir.join(crate::snapshots::recover(dir, id)?);
            assert_eq!(fs::read(restored.join(name))?, body.as_bytes());
        }
        assert!(!cache.join(next).try_exists()?);
        assert_eq!(fs::read(cache.join(live))?, b"live");
        assert_eq!(fs::read(cache.join(history))?, b"history");
        Ok(())
    }

    #[test]
    fn busy_block_reads_leave_candidates_for_revalidation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let state = temp.path();
        let cache = state.join("cache");
        fs::create_dir_all(&cache)?;
        let hash = stale(&cache, b"busy")?;
        let batch = std::slice::from_ref(&hash);
        let mut cat = Catalog::open(state)?;
        let db = crate::blocks::open(state)?;
        db.busy_timeout(Duration::ZERO)?;
        let mut pass = Pass {
            blocks: Some(db),
            ..Default::default()
        };
        let writer = crate::blocks::open(state)?;
        writer.execute_batch("BEGIN EXCLUSIVE")?;
        assert_eq!(cat.reclaim(state, &cache, "", batch, &mut pass)?, 0);
        assert!(cache.join(&hash).try_exists()?);
        writer.execute_batch("ROLLBACK")?;
        assert_eq!(cat.reclaim(state, &cache, "", batch, &mut pass)?, 4);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn sharing_violation_retries_after_reopen() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir()?;
        let state = root.path();
        let cache = state.join("cache");
        fs::create_dir_all(&cache)?;
        let path = cache.join(stale(&cache, b"retry")?);
        let handle = File::options().read(true).share_mode(1).open(&path)?;
        assert_eq!(Catalog::open(state)?.collect_garbage(state)?, 0);
        drop(handle);
        assert_eq!(fs::read(&path)?, b"retry");
        assert_eq!(Catalog::open(state)?.collect_garbage(state)?, 5);
        assert!(!path.try_exists()?);
        Ok(())
    }
}
