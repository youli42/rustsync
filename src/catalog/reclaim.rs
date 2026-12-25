use super::*;

const BATCH: usize = 24;

#[derive(Default)]
struct Pass {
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

            for entry in fs::read_dir(&directory)?.flatten() {
                let name = entry.file_name();
                let Some(hash) = name.to_str().and_then(|s| s.strip_suffix(suffix)) else {
                    continue;
                };
                if validate_hash(hash).is_err() || aged(&entry.path()).is_none() {
                    continue;
                }
                batch.push(hash.to_owned());
                if batch.len() == BATCH {
                    freed += self.reclaim(state, &directory, suffix, &batch, &mut pass)?;
                    batch.clear();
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
        let version = data_version(&self.0)?;
        let config = self.storage_config()?;
        if config.rebuilding.is_some() {
            return Ok(0);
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
            let mut head=db.prepare_cached("SELECT id FROM versions WHERE current=1 AND hash=?1 AND NOT EXISTS(SELECT 1 FROM plain_versions WHERE version=id) LIMIT 1")?;
            for hash in batch {
                if let Some(id) = head
                    .query_row([hash], |row| row.get::<_, i64>(0))
                    .optional()?
                    && crate::blocks::read_version(db, id, std::io::sink()).is_ok()
                {
                    verified.insert(hash.as_str());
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
        let _lock = crate::measure::start("gc_locked");
        if data_version(&tx)? != version || !dir.symlink_metadata()?.is_dir() {
            return Ok(0);
        }
        let block_tx = match blocks.as_mut() {
            Some(db) => match db.transaction_with_behavior(TransactionBehavior::Immediate) {
                Ok(guard) => Some(guard),
                Err(err) if err.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
                    return Ok(0);
                }
                Err(err) => return Err(err.into()),
            },
            None if bodies && state.join("blocks.sqlite3").is_file() => return Ok(0),
            None => None,
        };
        if let Some(db) = &block_tx
            && Some(data_version(db)?) != block_version
        {
            return Ok(0);
        }
        let mut freed = 0;
        for hash in batch {
            if bodies {
                if pending.contains(hash) || tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM replica_holds WHERE hash=?1) OR EXISTS(SELECT 1 FROM delta_bases WHERE hash=?1)")?.query_row([hash],|row|row.get::<_,bool>(0))?{continue}
                let live=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM files f WHERE f.hash=?1 AND NOT EXISTS(SELECT 1 FROM released_files r WHERE r.path=f.path AND r.hash=f.hash))")?.query_row([hash],|row|row.get::<_,bool>(0))?;
                if let Some(db) = &block_tx {
                    if db.prepare_cached("SELECT EXISTS(SELECT 1 FROM versions JOIN plain_versions ON version=id WHERE name IS NULL AND hash=?1)")?.query_row([hash],|row|row.get::<_,bool>(0))?{continue}
                    if live && !verified.contains(hash.as_str()) {
                        continue;
                    }
                } else if live {
                    continue;
                }
            } else if tx
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM file_previews WHERE hash=?1)")?
                .query_row([hash], |row| row.get::<_, bool>(0))?
            {
                continue;
            }
            let path = dir.join(format!("{hash}{suffix}"));
            if let Some(size) = aged(&path)
                && fs::remove_file(&path).is_ok()
            {
                freed += size;
            }
        }
        drop(block_tx);
        tx.commit()?;
        Ok(freed)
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
        let other = Catalog::open(root.path())?;
        other
            .0
            .execute("INSERT INTO files VALUES('doc',9,?1)", [hash])?;
        cat.reclaim(root.path(), &cache, "", &candidates, &mut Pass::default())?;
        assert!(path.exists());
        other.0.execute("DELETE FROM files", [])?;
        cat.collect_garbage(root.path())?;
        assert!(!path.exists());
        Ok(())
    }
}
