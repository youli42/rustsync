//! Layout conversion is deliberately two-phase. The durable target is recorded
//! before re-encoding, then every file can be retried by content and path.
use super::*;
use crate::{StorageKind, blocks};
use rusqlite::OptionalExtension;
use std::io::{Seek, Write};

impl FolderReplica {
    pub fn storage_kind(&self) -> Result<Option<StorageKind>> {
        Ok(Storage::load(&self.receiver.state)?.kind)
    }
    pub fn pending_storage(&self) -> Result<Option<StorageKind>> {
        Ok(Storage::load(&self.receiver.state)?.rebuilding)
    }

    /// Enable ordinary-file history for pre-layout desktop repositories.
    /// Existing opt-in mirror stores stay untouched until explicit conversion.
    pub fn enable_file_history(&self) -> Result<()> {
        let state = &self.receiver.state;
        let saved = Storage::load(state)?;
        if saved.kind.is_none() && !saved.options.block_store && saved.rebuilding.is_none() {
            Storage::update(state, |s| {
                s.kind = Some(StorageKind::Files);
                if s.options.history_limit == 0 {
                    s.options.history_limit = 5;
                }
            })?;
        }
        Ok(())
    }

    // Also covers an interrupted acceptance of a previous local edit.
    pub(super) fn seed_history(
        &self,
        entries: &[FileEntry],
        manifest: &BTreeMap<String, String>,
        root: &Dir,
        force: bool,
    ) -> Result<()> {
        let state = &self.receiver.state;
        let saved = Storage::load(state)?;
        if saved.kind != Some(StorageKind::Files) || manifest.is_empty() {
            return Ok(());
        }
        let resident = Catalog::open(state)?.resident_files()?;
        let mut db = blocks::open(state)?;
        let heads = db
            .prepare("SELECT path, hash FROM versions WHERE current=1")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        for e in entries {
            if resident.get(&e.path) != Some(&e.hash) {
                continue;
            }
            let current = heads.get(&e.path) == Some(&e.hash);
            let cache = state.join("cache").join(&e.hash);
            // A plain head is only a reference. Check the body independently,
            // while the working file can still repair it before the next edit.
            if current
                && !force
                && cache
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == e.size)
            {
                continue;
            }
            if !crate::catalog::body_is_valid(&cache, e)? {
                if hash_file(root, &e.path)?.as_ref() != Some(&e.hash) {
                    continue;
                }
                ensure_body(state, e, root.open(&e.path)?.into_std())?;
            }
            if !current {
                blocks::save_head(&mut db, e, None, saved.options.history_limit)?;
            }
        }
        Ok(())
    }

    pub fn initialize_files(&self) -> Result<()> {
        ensure!(
            self.repository_pairing()?.is_none(),
            "已有仓库需通过重建切换类型"
        );
        Storage::update(&self.receiver.state, |s| {
            s.kind = Some(StorageKind::Files);
            s.options.block_store = false;
            s.options.history_limit = 5;
        })
    }

    // Caller serializes with synchronization. The database locks also cover
    // explicit downloads, history restoration, local GC and peer publication.
    pub fn rebuild_storage(&self, target: StorageKind) -> Result<()> {
        let state = &self.receiver.state;
        let _replication = Catalog::lock_replication(state)?;
        let _sync = Catalog::lock_sync(state)?;
        let mut cat = Catalog::open(state)?;
        let saved = cat.load_storage()?;
        ensure!(
            saved.rebuilding.is_none_or(|k| k == target),
            "请先完成上一次重建"
        );
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        ensure!(
            saved.view_deletes.is_empty(),
            "请先处理挂载目录中的待确认删除"
        );
        let manifest = cat.resident_files()?;
        let mut entries = Vec::new();
        for (path, hash) in &manifest {
            let (_, entry) = cat.lookup(path)?;
            ensure!(entry.hash == *hash, "{path} 仍有待同步版本，请先完成同步");
            entries.push(entry);
        }
        let scan = crate::catalog::scan_tree(&root, None, true)?;
        for f in scan.values() {
            ensure!(
                manifest.get(&f.path) == Some(&f.hash),
                "「{}」有未同步的内容，请先同步",
                f.path
            );
        }
        let mut options = saved.options;
        options.block_store = target == StorageKind::Blocks;
        if saved.kind.is_none() && options.history_limit == 0 && !saved.options.block_store {
            options.history_limit = 5;
        }
        let task = crate::index_task::Task::new(state, "重建仓库存储", entries.len());
        cat.clear_working_copy()?;
        cat.update_storage(|s| s.rebuilding = Some(target))?;
        let mut db = blocks::open(state)?;
        for entry in &entries {
            let file = scan.get(&entry.path);
            let source = if file.is_some() {
                root.open(&entry.path)?.into_std()
            } else {
                crate::catalog::local_body(state, entry)?
                    .with_context(|| format!("「{}」缺少可验证的本地内容", entry.path))?
            };
            match target {
                StorageKind::Blocks => {
                    blocks::record(&mut db, entry, source, options.history_limit)?;
                    verify_block_head(&db, entry)?;
                }
                StorageKind::Files => {
                    ensure_body(state, entry, source)?;
                    if file.is_none() {
                        crate::network::prepare_target(&root, Path::new(&entry.path))?;
                        let (mut tmp, _) = temporary_slot(&root, &self.directory, "staging")?;
                        io::copy(
                            &mut File::open(state.join("cache").join(&entry.hash))?,
                            tmp.as_file_mut(),
                        )?;
                        apply_times(tmp.as_file(), entry)?;
                        tmp.as_file_mut().sync_all()?;
                        tmp.persist_noclobber(self.directory.join(&entry.path))?;
                    }
                    ensure!(
                        hash_file(&root, &entry.path)?.as_ref() == Some(&entry.hash),
                        "恢复时文件已改变"
                    );
                    blocks::save_head(&mut db, entry, None, options.history_limit)?;
                }
            }
            task.advance(1);
        }
        drop(task);
        blocks::convert_history(&mut db, options.block_store)?;
        if target == StorageKind::Blocks {
            // No removal until every file has been read back from committed
            // chunks. The final check also catches late edits and open writers.
            for entry in &entries {
                if scan.contains_key(&entry.path) {
                    remove_verified(&root, state, &entry.path, &entry.hash)?;
                }
            }
        }
        // Only signed directories are safe to remove when compacting.
        // Plain storage also needs the directories with no resident files.
        let dirs = cat.member_view()?.trees();
        if target == StorageKind::Blocks {
            for path in dirs.keys().rev() {
                if root.canonicalize(path).is_ok_and(|p| p == Path::new(path)) {
                    let _ = root.remove_dir(path);
                }
            }
        } else {
            for path in dirs.keys() {
                directories_sync::ensure_directory(&root, path)?;
            }
        }
        cat.update_storage(|s| {
            s.view_moves.clear();
            s.kind = Some(target);
            s.options = options;
            s.rebuilding = None;
        })?;
        self.local_index.lock().unwrap().clear();
        cat.collect_garbage(state)?;
        Ok(())
    }

    pub(super) fn track_local(&self, entries: &[FileEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let state = &self.receiver.state;
        let saved = Storage::load(state)?;
        let Some(kind) = saved.kind else {
            return Ok(());
        };
        let mut db = blocks::open(state)?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        for entry in entries {
            let file = root.open(&entry.path)?.into_std();
            match kind {
                StorageKind::Files => {
                    ensure_body(state, entry, file)?;
                    blocks::save_head(&mut db, entry, None, saved.options.history_limit)?;
                }
                StorageKind::Blocks => {
                    blocks::record(&mut db, entry, file, saved.options.history_limit)?;
                    verify_block_head(&db, entry)?;
                    remove_verified(&root, state, &entry.path, &entry.hash)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn track_download(&self, entry: &FileEntry, cache: &Path) -> Result<bool> {
        let state = &self.receiver.state;
        let saved = Storage::load(state)?;
        match saved.kind {
            Some(StorageKind::Blocks) => {
                let mut db = blocks::open(state)?;
                blocks::record(
                    &mut db,
                    entry,
                    File::open(cache)?,
                    saved.options.history_limit,
                )?;
                verify_block_head(&db, entry)?;
                Ok(true)
            }
            Some(StorageKind::Files) => {
                blocks::save_head(
                    &mut blocks::open(state)?,
                    entry,
                    None,
                    saved.options.history_limit,
                )?;
                Ok(false)
            }
            None => Ok(false),
        }
    }
}

fn verify_block_head(db: &rusqlite::Connection, entry: &FileEntry) -> Result<()> {
    blocks::verify_packed_head(db, entry)?;
    // Retire only this already-verified content address. Other downloads,
    // delta bases and in-flight cache entries retain their normal GC grace.
    let state = Path::new(db.path().context("缺少分块库路径")?)
        .parent()
        .context("分块库路径无效")?
        .canonicalize()?;
    let path = state.join("cache").join(&entry.hash);
    if path.try_exists()? && path.symlink_metadata()?.is_file() && path.canonicalize()? == path {
        let mut hash = blake3::Hasher::new();
        hash.update_reader(File::open(&path)?)?;
        if hash.finalize().to_hex().as_str() == entry.hash
            && !Catalog::open(&state)?.is_held(&entry.hash)?
            && !blocks::needed_by_plain_history(db, &entry.hash)?
        {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

pub(super) fn ensure_body(state: &Path, entry: &FileEntry, mut file: File) -> Result<()> {
    let cache = state.join("cache");
    fs::create_dir_all(&cache)?;
    ensure!(cache.canonicalize()? == cache, "缓存目录路径异常");
    let target = cache.join(&entry.hash);
    if target.try_exists()? {
        ensure!(
            target.canonicalize()? == target && target.symlink_metadata()?.is_file(),
            "缓存路径异常"
        );
        let mut hash = blake3::Hasher::new();
        hash.update_reader(File::open(&target)?)?;
        if hash.finalize().to_hex().as_str() == entry.hash {
            return Ok(());
        }
    }
    let mut tmp = NamedTempFile::new_in(cache)?;
    file.rewind()?;
    let mut buf = vec![0; 128 * 1024];
    let mut hash = blake3::Hasher::new();
    loop {
        use std::io::Read;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        tmp.write_all(&buf[..n])?;
    }
    ensure!(
        hash.finalize().to_hex().as_str() == entry.hash,
        "文件在重建期间发生变化"
    );
    tmp.as_file().sync_all()?;
    tmp.persist(target)?;
    Ok(())
}

// The caller holds a stable, exclusive file handle until Windows accepts
// the new placeholder identity. A retry after publication is idempotent.
impl FolderReplica {
    /// An online-only file may have no local head yet. Capture its original
    /// revision before accepting the first edit so it remains recoverable.
    pub async fn prepare_edit_base(&self, path: &str, expected: &str) -> Result<()> {
        let state = &self.receiver.state;
        let options = Storage::load(state)?;
        ensure!(
            options.kind == Some(StorageKind::Blocks) && options.rebuilding.is_none(),
            "分块存储尚未就绪"
        );
        if options.options.history_limit == 0
            || blocks::open(state)?.query_row(
                "SELECT EXISTS(SELECT 1 FROM versions WHERE path=?1 AND hash=?2 AND current=1)",
                rusqlite::params![path, expected],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(());
        }
        let (_, entry) = Catalog::open(state)?.lookup(path)?;
        if entry.hash != expected {
            return Ok(());
        } // Publication retry or conflict.
        let mut body = self.cloud_body(path, expected).await?;
        let _replication = Catalog::lock_replication(state)?;
        let _sync = Catalog::lock_sync(state)?;
        ensure!(
            Catalog::open(state)?.lookup(path)?.1.hash == expected,
            "文件版本已变化，请保留本机编辑"
        );
        let current = Storage::load(state)?;
        ensure!(
            current.kind == Some(StorageKind::Blocks) && current.rebuilding.is_none(),
            "分块存储尚未就绪"
        );
        body.rewind()?;
        blocks::record(
            &mut blocks::open(state)?,
            &entry,
            body,
            current.options.history_limit,
        )
    }

    /// Merge sparse edits into a private temporary base, never the working tree.
    pub async fn stage_edit(&self, path: &str, expected: &str) -> Result<File> {
        let state = &self.receiver.state;
        let (_, entry) = Catalog::open(state)?.lookup(path)?;
        ensure!(entry.hash == expected, "仓库版本已变化，已保留本地编辑");
        let mut staged = tempfile::tempfile_in(state)?;
        {
            let mut db = blocks::open(state)?;
            let tx = db.transaction()?;
            let version = tx
                .query_row(
                    "SELECT id FROM versions WHERE current=1 AND hash=?1 AND path=?2",
                    rusqlite::params![expected, path],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?;
            if let Some(id) = version {
                blocks::read_version(&tx, id, &mut staged)?;
                return Ok(staged);
            }
        }
        let mut original = self.cloud_body(path, expected).await?;
        original.rewind()?;
        blocks::copy_checked(original, &mut staged, expected, entry.size)?;
        Ok(staged)
    }

    pub fn commit_view_file(
        &self,
        path: &str,
        expected: Option<&str>,
        file: File,
    ) -> Result<String> {
        crate::catalog::validate_path(path)?;
        let state = &self.receiver.state;
        let _replication = Catalog::lock_replication(state)?;
        let _sync = Catalog::lock_sync(state)?;
        view::packed(&Catalog::open(state)?)?;
        self.commit_file_locked(path, expected, file, None)
    }

    pub(super) fn commit_file_locked(
        &self,
        path: &str,
        expected: Option<&str>,
        mut file: File,
        plain: Option<&Dir>,
    ) -> Result<String> {
        use crate::catalog::{FileTimestamp, FileTimestamps};
        let state = &self.receiver.state;
        let mut cat = Catalog::open(state)?;
        let saved = cat.load_storage()?;
        let (peer, replica) = cat.replica_owner()?.context("未连接本机仓库")?;
        ensure!(peer.is_repository(), "需要 RS3 仓库");
        directories_sync::check_file_path(&cat.member_view()?, path)?;
        let current = cat
            .replica_index(replica.ticket.share)?
            .1
            .into_iter()
            .find(|e| e.path == path);
        file.rewind()?;
        let mut digest = blake3::Hasher::new();
        digest.update_reader(&mut file)?;
        let hash = digest.finalize().to_string();
        let old = current.as_ref().map(|e| e.hash.as_str());
        ensure!(
            old == expected || old == Some(&hash),
            "仓库版本已变化，已保留本地编辑，请另存后同步"
        );
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "仅支持常规文件");
        let mtime = meta.modified().ok();
        let created = meta.created().ok();
        let entry = FileEntry {
            path: path.into(),
            hash: hash.clone(),
            size: meta.len(),
            scan: None,
            preview_hash: None,
            times: Some(FileTimestamps {
                modified: mtime.and_then(FileTimestamp::from_system),
                created: created.and_then(FileTimestamp::from_system),
            }),
        };
        entry.validate()?;
        file.rewind()?;
        // Finish staging before publishing. A short write (e.g. a full disk)
        // must not advance the signed index or remove the working copy.
        let staged = if let Some(root) = plain
            && old != Some(&hash)
        {
            let (mut temp, _) = temporary_slot(root, &self.directory, "staging")?;
            blocks::copy_checked(file.try_clone()?, temp.as_file_mut(), &hash, entry.size)?;
            apply_times(temp.as_file(), &entry)?;
            temp.as_file().sync_all()?;
            file.rewind()?;
            Some(temp)
        } else {
            None
        };
        if old != Some(&hash) {
            // Publish only after a verified body exists; a crash before
            // compaction can recover from the serving cache.
            ensure_body(state, &entry, file.try_clone()?)?;
            if let Some(root) = plain {
                ensure!(hash_file(root, path)?.as_deref() == old, "本机文件已变化");
            }
            publish_locked(
                &self.receiver,
                BTreeMap::from([(path.to_owned(), Some(entry.clone()))]),
                None,
            )?;
        }
        file.rewind()?;
        let mut db = blocks::open(state)?;
        if let Some(root) = plain {
            if let Some(temp) = staged {
                if let Some(old) = old {
                    remove_verified(root, state, path, old)?;
                }
                temp.persist_noclobber(self.directory.join(path))?;
            }
            blocks::save_head(&mut db, &entry, None, saved.options.history_limit)?;
        } else {
            blocks::record(&mut db, &entry, file, saved.options.history_limit)?;
            verify_block_head(&db, &entry)?;
        }
        cat.accept_local_copies(std::slice::from_ref(&entry))?;
        Ok(hash)
    }
}
