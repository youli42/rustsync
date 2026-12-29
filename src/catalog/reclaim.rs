use super::*;

const STAGE: &str = ".rustsync-gc-";
const BATCH: usize = 24;

// Only remove empty directories. On interruption leave every detached
// file named by its hash for a later, fully revalidated sweep.
struct Stage(PathBuf);
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

#[derive(Default)]
struct Pass {
    stage: Option<Stage>,
    restore_only: bool,
    #[cfg(test)]
    force_commit_failure: bool,
    #[cfg(test)]
    after_commit: Option<Box<dyn FnOnce() -> Result<()> + Send>>,
    locked: Option<Duration>,
    blocks: Option<Connection>,
    // Only reuse on the same connection until an external commit. This
    // collector itself never edits member_view or storage preferences.
    pending: Option<(i64, BTreeSet<String>)>,
}

// Keep the renamed file open through commit. Dropping it on rollback
// or interruption must leave its recoverable name in the stage directory.
#[cfg(windows)]
struct Detached(File);

#[cfg(windows)]
impl Detached {
    fn remove(self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };

        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the owned file and fixed-size disposition record outlive
        // the call. A refusal leaves the staged file for the next sweep.
        unsafe {
            SetFileInformationByHandle(
                self.0.as_raw_handle(),
                FileDispositionInfo,
                std::ptr::from_ref(&info).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            ) != 0
        }
    }
}

#[cfg(not(windows))]
struct Detached(PathBuf);

#[cfg(not(windows))]
impl Detached {
    fn remove(self) -> bool {
        fs::remove_file(self.0).is_ok()
    }
}

// Refuse to overwrite an earlier detached file, even on a collision.
// Shared Android volumes without RENAME_NOREPLACE defer reclamation.
#[cfg(windows)]
fn detach(path: &Path, target: &Path) -> Option<(Detached, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };

    // Check age and detach the very same file. Never follow a replaced link.
    let file = File::options()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let size = aged(file.metadata().ok()?)?;
    rename_handle(&file, target)?;
    Some((Detached(file), size))
}

#[cfg(windows)]
fn rename_handle(file: &File, target: &Path) -> Option<()> {
    use std::os::windows::{ffi::OsStrExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_RENAME_INFO, FileRenameInfo, SetFileInformationByHandle,
    };
    let name: Vec<_> = target.as_os_str().encode_wide().collect();
    let bytes = std::mem::size_of_val(name.as_slice());
    let length = size_of::<FILE_RENAME_INFO>() + bytes;
    let mut buffer = vec![0usize; length.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: pointer-aligned storage covers the fixed header plus every
    // UTF-16 byte. Zero initialization sets ReplaceIfExists=false and a
    // null root. Keep both the file and buffer alive for this synchronous call.
    let moved = unsafe {
        (*info).FileNameLength = bytes.try_into().ok()?;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
            name.len(),
        );
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfo,
            info.cast(),
            length.try_into().ok()?,
        )
    };
    (moved != 0).then_some(())
}

#[cfg(not(windows))]
fn detach(source: &Path, target: &Path) -> Option<(Detached, u64)> {
    let size = aged(source.symlink_metadata().ok()?)?;
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            source,
            rustix::fs::CWD,
            target,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .ok()
        .map(|_| (Detached(target.to_owned()), size))
    }
    #[cfg(not(any(
        windows,
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple"
    )))]
    {
        let _ = (source, target);
        None
    }
}

fn aged(meta: fs::Metadata) -> Option<u64> {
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

// Require an independently recorded size and agreement across both stores.
fn referenced_size(
    index: &Connection,
    blocks: Option<&Connection>,
    hash: &str,
) -> Result<Option<u64>> {
    let mut sizes = BTreeSet::new();
    let mut files = index.prepare(
        "SELECT DISTINCT size FROM files WHERE hash=?1 AND NOT EXISTS
         (SELECT 1 FROM released_files r WHERE r.path=files.path AND r.hash=files.hash)",
    )?;
    for size in files.query_map([hash], |row| row.get::<_, i64>(0))? {
        sizes.insert(size?);
    }
    if let Some(db) = blocks {
        let mut versions = db.prepare(
            "SELECT DISTINCT size FROM versions JOIN plain_versions ON version=id
             WHERE hash=?1 AND name IS NULL",
        )?;
        for size in versions.query_map([hash], |row| row.get::<_, i64>(0))? {
            sizes.insert(size?);
        }
    }
    Ok(if sizes.len() == 1 {
        sizes.pop_first().and_then(|s| s.try_into().ok())
    } else {
        None
    })
}

// Only a unique, verified staged instance may fill a missing live name.
// Never consume a conflicting destination, even when it has the same hash.
fn restore_body(cache: &Path, source: &Path, hash: &str, size: u64) -> Result<()> {
    let target = cache.join(hash);
    if target.symlink_metadata().is_ok() || !cache.symlink_metadata()?.is_dir() {
        return Ok(());
    }
    let mut candidates = 0;
    for entry in fs::read_dir(cache)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(STAGE) && entry.file_type()?.is_dir() {
            match entry.path().join(hash).symlink_metadata() {
                Ok(_) => candidates += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
    }
    if candidates != 1 || !source.symlink_metadata()?.is_file() {
        return Ok(());
    }
    let mut opts = File::options();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_READ,
        };
        opts.access_mode(DELETE | FILE_GENERIC_READ)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = opts.open(source)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != size {
        return Ok(());
    }
    let mut digest = blake3::Hasher::new();
    digest.update_reader(&mut file)?;
    if digest.finalize().to_hex().as_str() != hash {
        return Ok(());
    }
    // This only restores a reference committed BEFORE the recovery transaction.
    // A rollback never needs to undo publication: either name preserves the bytes.
    #[cfg(windows)]
    rename_handle(&file, &target).context("restore staged cache body")?;
    #[cfg(not(windows))]
    {
        // No handle-relative rename here. Publish verified bytes without
        // ever removing a path that could have been replaced since open.
        file.rewind()?;
        let mut tmp = NamedTempFile::new_in(cache)?;
        crate::blocks::copy_checked(file, tmp.as_file_mut(), hash, size)?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(target)?;
    }
    Ok(())
}

impl Catalog {
    // Never run a destructive sweep on open. A late reference may not have
    // arrived yet. Reuse the final locked checks for staged bodies only.
    pub(crate) fn recover_staged(&mut self) {
        let state = self.1.clone();
        if let Err(error) = self.scan_cache(&state, true) {
            eprintln!("暂存缓存恢复延后: {error:#}");
        }
    }

    // 等待后台任务完成，避免同步 API 返回后仍有清理线程持有临时目录或数据库。
    pub async fn collect_in_background(state: &Path, sync: Option<CatalogLock>) -> Result<u64> {
        let state = state.to_owned();
        tokio::task::spawn_blocking(move || {
            // Preview hits and service writes (ensure_body) may precede
            // index publication. Their callers hold sync.lock across both.
            // Keep ownership even on cancellation. Never wait for sync.lock
            // from a standalone download, which might hold replication.lock.
            let Some(sync) = sync.or_else(|| Self::try_lock_file(&state, "sync.lock").ok()) else {
                return Ok(0);
            };
            let freed = Self::open(&state)?.collect_garbage(&state)?;
            drop(sync);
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
        let freed = self.scan_cache(state, false)?;
        #[cfg(test)]
        crate::perf_matrix::record_sweep(&_sweep.0, freed);
        Ok(freed)
    }

    fn scan_cache(&mut self, state: &Path, restore_only: bool) -> Result<u64> {
        let mut freed = 0;
        for (name, suffix) in [("cache", ""), ("previews", ".jpg")] {
            if restore_only && !suffix.is_empty() {
                continue;
            }
            let directory = state.join(name);
            if !directory.try_exists()? || !directory.symlink_metadata()?.is_dir() {
                continue;
            }
            let mut batch = Vec::new();
            let mut pass = Pass {
                restore_only,
                ..Default::default()
            };
            // Start conservatively on unknown disks. Adapt only to time under
            // the write lock, excluding verification and competing writers.
            let mut limit = 8;

            for entry in fs::read_dir(&directory)?.flatten() {
                let name = entry.file_name();
                // A crash may leave a detached batch. Recheck it just like
                // live candidates, without touching any replacement at the old path.
                if name.to_str().is_some_and(|n| n.starts_with(STAGE))
                    && entry.file_type()?.is_dir()
                {
                    let stage = entry.path();
                    if pass.stage.as_ref().is_some_and(|active| active.0 == stage) {
                        continue;
                    }
                    let mut hashes = Vec::new();
                    for item in fs::read_dir(&stage)? {
                        let item = item?;
                        if let Some(hash) = item
                            .file_name()
                            .to_str()
                            .and_then(|n| n.strip_suffix(suffix))
                            && validate_hash(hash).is_ok()
                            && item.file_type()?.is_file()
                        {
                            hashes.push(hash.to_owned());
                        }
                    }
                    for chunk in hashes.chunks(BATCH) {
                        freed += self.reclaim(state, &stage, suffix, chunk, &mut pass)?;
                    }
                    if !restore_only && fs::remove_dir(&stage).is_err() && stage.exists() {
                        eprintln!("保留待核验的回收文件 {}", stage.display());
                    }
                    continue;
                }
                if restore_only {
                    continue;
                }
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
                        Some(10..) => (limit / 2).max(4),
                        _ => limit,
                    };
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
        let block_version = blocks.as_ref().map(data_version).transpose()?;
        if pass.pending.as_ref().is_none_or(|(v, _)| *v != version) {
            let hashes = if bodies {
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
        if !pass.restore_only && pass.stage.is_none() {
            let base = state.join(if bodies { "cache" } else { "previews" });
            let Ok(tmp) = tempfile::Builder::new().prefix(STAGE).tempdir_in(base) else {
                return Ok(Some(0));
            };
            pass.stage = Some(Stage(tmp.keep()));
        }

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
                if row.get::<_, bool>(1)? || row.get::<_, bool>(2)? {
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
        // Both IMMEDIATE transactions must cover detachment: materialize
        // publishes under the catalog lock, plain history under the block lock.
        // A private, newly created directory prevents destination collisions.
        let mut detached = Vec::new();
        for hash in batch {
            if protected.contains(hash) || pending.contains(hash) {
                let cache = state.join("cache");
                if bodies
                    && dir != cache
                    && let Some(size) = referenced_size(&tx, block_tx.as_deref(), hash)?
                    && let Err(error) = restore_body(&cache, &dir.join(hash), hash, size)
                {
                    eprintln!("暂存文件保留待重试: {error:#}");
                }
                continue;
            }
            let Some(stage) = pass.stage.as_ref() else {
                continue;
            };
            let name = format!("{hash}{suffix}");
            let path = dir.join(&name);
            let target = stage.0.join(name);
            if let Some(item) = detach(&path, &target) {
                detached.push(item);
            }
        }
        drop(block_tx);
        #[cfg(test)]
        if pass.force_commit_failure {
            tx.execute_batch("CREATE TEMP TABLE parent(id INTEGER PRIMARY KEY);
                CREATE TEMP TABLE child(id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
                INSERT INTO child VALUES(1);")?;
        }
        tx.commit()?;
        pass.locked = Some(acquired.elapsed());
        drop(_lock);
        #[cfg(test)]
        if let Some(hook) = pass.after_commit.take() {
            hook()?;
        }
        let unlocked = Instant::now();
        for (target, size) in detached {
            if target.remove() {
                freed += size;
            }
        }
        // Unlinking already leaves SQLite available to competing writers.
        // Count this time towards the pause between batches.
        if let Some(delay) = Duration::from_millis(3).checked_sub(unlocked.elapsed()) {
            std::thread::sleep(delay);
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
    fn reuse_on_both_sides_of_reclaim_commit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path();
        let cache = state.join("cache");
        fs::create_dir(&cache)?;
        let mut cat = Catalog::open(state)?;
        let peer = Peer::repository(SecretKey::generate().public());
        cat.0
            .execute("INSERT INTO source VALUES(1,?1)", [peer.to_string()])?;
        let hash = stale(&cache, b"important")?;
        let path = cache.join(&hash);
        cat.0
            .execute("INSERT INTO files VALUES('doc',9,?1)", [&hash])?;
        let mut other = Catalog::open(state)?;
        let (_, entry) = other.lookup("doc")?;
        cat.release("doc", state)?;
        stale(&cache, b"important")?;
        assert_eq!(
            other.materialize(peer, &entry, state, None)?,
            Some(path.clone())
        );
        assert_eq!(cat.collect_garbage(state)?, 0);
        assert_eq!(fs::read(&path)?, b"important");

        cat.release("doc", state)?;
        stale(&cache, b"important")?;
        let owned = state.to_owned();
        let mut pass = Pass {
            after_commit: Some(Box::new(move || {
                // Hit the old file if it is still visible, otherwise publish again.
                if other.materialize(peer, &entry, &owned, None)?.is_none() {
                    let mut temp = NamedTempFile::new_in(&owned)?;
                    temp.write_all(b"important")?;
                    temp.as_file()
                        .set_modified(SystemTime::now() - 2 * GARBAGE_GRACE)?;
                    other
                        .materialize(peer, &entry, &owned, Some(temp))?
                        .unwrap();
                }
                assert!(!other.is_released(&entry)?);
                Ok(())
            })),
            ..Default::default()
        };
        cat.reclaim(state, &cache, "", &[hash], &mut pass)?;
        assert!(pass.after_commit.is_none());
        assert_eq!(fs::read(path)?, b"important");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn staged_handle_only_deletes_after_explicit_disposition() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let old = dir.join(stale(dir, b"old")?);
        let stage = dir.join("stage");
        let (file, _) = detach(&old, &stage).unwrap();
        drop(file);
        assert_eq!(fs::read(&stage)?, b"old");
        let (file, _) = detach(&stage, &old).unwrap();
        fs::write(&stage, b"replacement")?;
        assert!(file.remove());
        assert!(!old.try_exists()?);
        assert_eq!(fs::read(stage)?, b"replacement");
        Ok(())
    }

    #[test]
    fn detach_does_not_replace_any_existing_destination() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let old = tmp.path().join("old");
        let new = tmp.path().join("new");
        fs::write(&old, b"one")?;
        fs::write(&new, b"two")?;
        File::options()
            .write(true)
            .open(&old)?
            .set_modified(SystemTime::now() - 2 * GARBAGE_GRACE)?;
        assert!(detach(&old, &new).is_none());
        assert_eq!(fs::read(old)?, b"one");
        assert_eq!(fs::read(new)?, b"two");
        Ok(())
    }

    #[test]
    fn failed_commit_preserves_detached_bytes_for_revalidation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path();
        let cache = state.join("cache");
        fs::create_dir(&cache)?;
        let hash = stale(&cache, b"rollback")?;
        let mut pass = Pass {
            force_commit_failure: true,
            ..Default::default()
        };
        let mut cat = Catalog::open(state)?;
        cat.0.execute_batch("PRAGMA foreign_keys=ON")?;
        let err = cat
            .reclaim(state, &cache, "", std::slice::from_ref(&hash), &mut pass)
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        );
        drop(cat);
        drop(pass);
        let stage = fs::read_dir(&cache)?.next().unwrap()?.path();
        assert_eq!(fs::read(stage.join(&hash))?, b"rollback");
        assert_eq!(Catalog::open(state)?.collect_garbage(state)?, 8);
        Ok(())
    }

    #[tokio::test]
    async fn standalone_sweep_leaves_previews_until_index_commit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path();
        let dir = state.join("previews");
        fs::create_dir(&dir)?;
        let hash = stale(&dir, b"preview")?;
        let path = dir.join(format!("{hash}.jpg"));
        fs::rename(dir.join(&hash), &path)?;
        let mut cat = Catalog::open(state)?;
        let owned = state.to_owned();
        let sync = tokio::task::spawn_blocking(move || Catalog::lock_sync(&owned)).await??;
        let cache = state.join("cache");
        fs::create_dir(&cache)?;
        let body = stale(&cache, b"pending")?;
        assert_eq!(Catalog::collect_in_background(state, None).await?, 0);
        assert_eq!(fs::read(cache.join(&body))?, b"pending");
        cat.0
            .execute("INSERT INTO files VALUES('doc',7,?1)", [&body])?;
        cat.0
            .execute("INSERT INTO file_previews VALUES('doc',?1)", [&hash])?;
        drop(sync);
        assert_eq!(Catalog::collect_in_background(state, None).await?, 0);
        assert_eq!(fs::read(&path)?, b"preview");
        cat.0.execute("DELETE FROM file_previews", [])?;
        assert_eq!(cat.collect_garbage(state)?, 7);
        Ok(())
    }

    #[test]
    fn detached_batch_survives_interruption_without_overwriting_reuse() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path();
        let cache = state.join("cache");
        fs::create_dir(&cache)?;
        let hash = stale(&cache, b"retained")?;
        let mut pass = Pass {
            after_commit: Some(Box::new(|| anyhow::bail!("interrupted before unlink"))),
            ..Default::default()
        };
        let result = Catalog::open(state)?.reclaim(
            state,
            &cache,
            "",
            std::slice::from_ref(&hash),
            &mut pass,
        );
        assert!(result.unwrap_err().to_string().contains("interrupted"));
        assert!(!cache.join(&hash).try_exists()?);
        let stage = fs::read_dir(&cache)?.next().unwrap()?.path();
        assert_eq!(fs::read(stage.join(&hash))?, b"retained");
        let mut cat = Catalog::open(state)?;
        cat.0
            .execute("INSERT INTO files VALUES('doc',8,?1)", [&hash])?;
        fs::write(cache.join(&hash), b"retained")?;
        assert_eq!(cat.collect_garbage(state)?, 0);
        assert_eq!(fs::read(stage.join(&hash))?, b"retained");
        cat.0.execute("DELETE FROM files", [])?;
        assert_eq!(cat.collect_garbage(state)?, 8);
        assert!(!stage.try_exists()?);
        assert_eq!(fs::read(cache.join(&hash))?, b"retained");
        Ok(())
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
    #[test]
    fn staged_recovery_requires_unique_verified_unoccupied_body() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path();
        let mut cat = Catalog::open(state)?;
        let cache = state.join("cache");
        let a = cache.join(format!("{STAGE}a"));
        let b = cache.join(format!("{STAGE}b"));
        fs::create_dir_all(&a)?;
        fs::create_dir(&b)?;
        let hash = stale(&a, b"original")?;
        let source = a.join(&hash);
        let live = cache.join(&hash);
        cat.recover_staged();
        assert!(!live.exists());
        cat.0
            .execute("INSERT INTO files VALUES('doc',8,?1)", [&hash])?;
        fs::write(b.join(&hash), b"conflict")?;
        cat.recover_staged();
        assert!(!live.exists());
        assert_eq!(fs::read(b.join(&hash))?, b"conflict");
        fs::remove_file(b.join(&hash))?;
        fs::write(&live, b"new data")?;
        cat.recover_staged();
        assert_eq!(fs::read(&live)?, b"new data");
        fs::remove_file(&live)?;
        let db = crate::blocks::open(state)?;
        db.execute(
            "INSERT INTO versions(path,hash,size,recorded,current) VALUES('old',?1,7,1,0)",
            [&hash],
        )?;
        db.execute(
            "INSERT INTO plain_versions VALUES(?1,NULL)",
            [db.last_insert_rowid()],
        )?;
        cat.recover_staged();
        assert!(!live.exists());
        db.execute("UPDATE versions SET size=8", [])?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _busy = File::options().read(true).share_mode(1).open(&source)?;
            cat.recover_staged();
            assert!(!live.exists());
        }
        assert_eq!(fs::read(&source)?, b"original");
        cat.recover_staged();
        cat.recover_staged();
        assert_eq!(fs::read(&live)?, b"original");
        Ok(())
    }

    #[test]
    fn recovery_rejects_wrong_digest_and_survives_failed_commit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path();
        let mut cat = Catalog::open(state)?;
        let cache = state.join("cache");
        let stage = cache.join(format!("{STAGE}test"));
        fs::create_dir_all(&stage)?;
        let hash = stale(&stage, b"original")?;
        let wrong = blake3::hash(b"different").to_string();
        fs::write(stage.join(&wrong), b"corrupted")?;
        cat.0
            .execute("INSERT INTO files VALUES('bad',9,?1)", [&wrong])?;
        cat.0
            .execute("INSERT INTO files VALUES('doc',8,?1)", [&hash])?;
        let mut pass = Pass {
            restore_only: true,
            force_commit_failure: true,
            ..Default::default()
        };
        let err = cat
            .reclaim(state, &stage, "", std::slice::from_ref(&hash), &mut pass)
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        );
        drop(cat);
        let mut reopened = Catalog::open(state)?;
        reopened.recover_staged();
        assert_eq!(fs::read(cache.join(hash))?, b"original");
        assert!(!cache.join(&wrong).exists());
        assert_eq!(fs::read(stage.join(wrong))?, b"corrupted");
        Ok(())
    }

    #[test]
    fn late_index_restores_sole_staged_body_without_manual_republish() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path();
        let cache = state.join("cache");
        fs::create_dir(&cache)?;
        let hash = stale(&cache, b"only copy")?;
        let mut pass = Pass {
            after_commit: Some(Box::new(|| anyhow::bail!("interrupted"))),
            ..Default::default()
        };
        let mut cat = Catalog::open(state)?;
        assert!(
            cat.reclaim(state, &cache, "", std::slice::from_ref(&hash), &mut pass)
                .is_err()
        );
        drop(pass);
        assert!(!cache.join(&hash).exists());
        let peer = Peer {
            id: SecretKey::generate().public(),
            addr: "127.0.0.1:1".parse()?,
            share: None,
        };
        let entry = FileEntry {
            path: "doc".into(),
            size: 9,
            hash: hash.clone(),
            preview_hash: None,
            times: None,
            scan: None,
        };
        cat.save_index(peer, std::slice::from_ref(&entry), None, None, vec![], true)?;
        assert_eq!(fs::read(cache.join(&hash))?, b"only copy");
        let mut other = Catalog::open(state)?;
        let join = std::thread::scope(|scope| -> Result<_> {
            let sweep = scope.spawn(|| cat.collect_garbage(state));
            let body = other
                .materialize(peer, &entry, state, None)?
                .context("lost cache hit")?;
            assert_eq!(fs::read(&body)?, b"only copy");
            sweep.join().unwrap()
        })?;
        assert_eq!(join, 0);
        assert_eq!(fs::read(cache.join(hash))?, b"only copy");
        Ok(())
    }
}
