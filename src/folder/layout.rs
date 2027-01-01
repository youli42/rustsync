//! Repository layout management and operations on local and projected files.
use super::*;
use crate::storage::{cache, compat, rebuild};
use crate::{StorageKind, blocks};
use rusqlite::OptionalExtension;
use std::io::Seek;

fn check_slot(directory: &Path, slot: &Path) -> Result<()> {
    ensure!(
        slot.parent() == Some(directory)
            && slot
                .file_name()
                .and_then(|v| v.to_str())
                .and_then(|v| v.strip_prefix(".RustSync-removing-"))
                .is_some_and(|s| s.len() == 16 && s.bytes().all(|c| c.is_ascii_alphanumeric()))
            && slot.symlink_metadata()?.is_dir()
            && slot.canonicalize()? == slot,
        "删除暂存路径异常"
    );
    Ok(())
}

fn check_identity(state: &Path, pairing: &str) -> Result<()> {
    let index = state.join("index.sqlite3");
    ensure!(
        state.symlink_metadata()?.is_dir()
            && state.canonicalize()? == state
            && index.symlink_metadata()?.is_file(),
        "仓库元数据路径异常"
    );
    let db =
        rusqlite::Connection::open_with_flags(index, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let saved: String = db.query_row("SELECT peer FROM source", [], |row| row.get(0))?;
    ensure!(saved == pairing, "仓库身份已变化");
    Ok(())
}

// Keep the identity check usable across interrupted recursive cleanup.
// After removing the index the only remaining operation is a non-recursive
// rmdir, which also handles a restart at that exact boundary.
fn clean_staged(state: &Path, pairing: &str) -> Result<()> {
    ensure!(
        state.symlink_metadata()?.is_dir() && state.canonicalize()? == state,
        "仓库元数据路径异常"
    );
    if fs::read_dir(state)?.next().is_some() {
        check_identity(state, pairing)?;
        // NTFS can open index.sqlite3 even when the stored directory entry
        // is INDEX.SQLITE3. Compare against the resolved on-disk name.
        let index = state.join("index.sqlite3").canonicalize()?;
        ensure!(index.parent() == Some(state), "仓库索引路径异常");
        for entry in fs::read_dir(state)? {
            let entry = entry?;
            if entry.path() == index {
                continue;
            }
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        fs::remove_file(index)?;
    }
    fs::remove_dir(state)?;
    Ok(())
}

impl FolderReplica {
    /// Only the registered folder can authorize removing its own private state.
    pub fn check_removal(&self, pairing: &str) -> Result<()> {
        let state = self.directory.join(METADATA);
        ensure!(
            state == self.receiver.state
                && self.directory.canonicalize()? == self.directory
                && state.symlink_metadata()?.is_dir()
                && state.canonicalize()? == state
                && state.join("index.sqlite3").symlink_metadata()?.is_file(),
            "仓库目录已变化"
        );
        ensure!(
            self.repository_pairing()?.as_deref() == Some(pairing),
            "仓库身份已变化"
        );
        ensure!(self.pending_storage()?.is_none(), "请先完成存储重建");
        for entry in fs::read_dir(state)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("pending-release-") || name.starts_with("pending-delete-") {
                // A failed rollback may have left the only copy of a late edit here.
                // Empty release slots can survive a failed directory cleanup.
                if name.starts_with("pending-release-")
                    && entry.file_type()?.is_dir()
                    && fs::read_dir(entry.path())?.next().is_none()
                {
                    continue;
                }
                anyhow::bail!("请先保全暂存文件：{}", entry.path().display());
            }
        }
        Ok(())
    }

    /// The caller has stopped serving and holds the repository management locks.
    /// Restore only resident heads, without rewriting the history being discarded.
    pub fn stage_removal(&self, pairing: &str, slot: &Path) -> Result<()> {
        self.check_removal(pairing)?;
        let state = &self.receiver.state;
        let _replication =
            Catalog::try_lock_replication(state).context("仓库仍在传输，请稍后重试")?;
        let _sync = Catalog::lock_sync(state)?;
        self.check_removal(pairing)?;
        if self.storage_kind()? == Some(StorageKind::Blocks) {
            let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
            let cat = Catalog::open(state)?;
            for path in cat.member_view()?.trees().keys() {
                directories_sync::ensure_directory(&root, path)?;
            }
            for entry in cat.resident_entries()? {
                let path = &entry.path;
                if hash_file(&root, path)?.is_none() {
                    let source =
                        crate::catalog::local_body(state, &entry, Some(StorageKind::Blocks))?
                            .with_context(|| format!("无法还原「{path}」"))?;
                    rebuild::restore_resident(&root, &self.directory, &entry, source)?;
                }
                ensure!(
                    hash_file(&root, path)?.as_ref() == Some(&entry.hash),
                    "「{path}」与本机分块版本冲突，已保留双方"
                );
            }
        }
        self.check_removal(pairing)?;
        check_slot(&self.directory, slot)?;
        ensure!(fs::read_dir(slot)?.next().is_none(), "暂存目录非空");
        let staged = slot.join(METADATA);
        // Windows prohibits renaming a parent of open lock files. The app
        // still holds its sync and policy locks, with serving already stopped.
        #[cfg(windows)]
        drop((_sync, _replication));
        fs::rename(state, &staged).context("无法移出仓库元数据，请关闭占用文件的程序")?;
        Ok(())
    }

    /// The caller loads the exact staging directory and commit decision from
    /// the same preferences file as the repository list. Never scan by prefix.
    pub fn finish_removal(
        directory: &Path,
        slot: &Path,
        pairing: &str,
        committed: bool,
    ) -> Result<()> {
        ensure!(directory.canonicalize()? == directory, "仓库路径已改变");
        let original = directory.join(METADATA);
        let staged = slot.join(METADATA);
        if slot.try_exists()? {
            check_slot(directory, slot)?;
            if staged.try_exists()? {
                if committed {
                    clean_staged(&staged, pairing)?;
                } else {
                    check_identity(&staged, pairing)?;
                    ensure!(!original.try_exists()?, "原位置已有元数据，已保留暂存副本");
                    fs::rename(&staged, &original)?;
                }
            }
            // Only remove an empty slot. Never delete unrelated siblings.
            fs::remove_dir(slot)?;
        }
        if !committed {
            check_identity(&original, pairing)?;
        }
        Ok(())
    }

    pub fn storage_layout(&self) -> Result<storage::StorageLayout> {
        Catalog::open(&self.receiver.state)?.storage_config()
    }

    pub fn storage_kind(&self) -> Result<Option<StorageKind>> {
        Ok(self.storage_layout()?.kind)
    }

    pub fn pending_storage(&self) -> Result<Option<StorageKind>> {
        Ok(self.storage_layout()?.rebuilding)
    }

    /// Enable ordinary-file history for pre-layout desktop repositories.
    /// Existing opt-in mirror stores stay untouched until explicit conversion.
    pub fn enable_file_history(&self) -> Result<()> {
        compat::enable_file_history(&self.receiver.state)
    }

    /// Retry an offline overwrite without exposing private history over the
    /// network. Peers still enforce their own live, signed path and hash.
    pub async fn ensure_history_body(&self, id: i64) -> Result<()> {
        let state = &self.receiver.state;
        let Some(entry) = compat::missing_history_body(state, id)? else {
            return Ok(());
        };
        let catalog = Catalog::open(state)?;
        let (peer, replica) = catalog.replica_owner()?.context("仓库未连接")?;
        let client = self.receiver.replica_client(peer, replica)?;
        for candidate in client
            .candidates()?
            .into_iter()
            .take(crate::peer::MAX_ROUTES)
        {
            if let Ok((body, _)) = Box::pin(client.file(candidate, &entry, None)).await {
                blocks::recover_plain(&mut blocks::open(state)?, &entry, body.into_file(), false)?;
                return Ok(());
            }
        }
        anyhow::bail!("没有在线设备仍在共享此版本。请在保留旧版的设备上从历史记录恢复副本。")
    }

    pub fn initialize_files(&self) -> Result<()> {
        ensure!(
            self.repository_pairing()?.is_none(),
            "已有仓库需通过重建切换类型"
        );
        let mut catalog = Catalog::open(&self.receiver.state)?;
        let saved = catalog.storage_config()?;
        ensure!(saved.rebuilding.is_none(), "请先完成上一次重建");
        let mut files = saved;
        files.kind = Some(StorageKind::Files);
        files.options.block_store = false;
        files.options.history_limit = storage::DEFAULT_HISTORY_LIMIT;
        catalog.replace_layout(saved, files)
    }

    // Caller serializes with synchronization. The database locks also cover
    // explicit downloads, history restoration, local GC and peer publication.
    pub fn rebuild_storage(&self, target: StorageKind) -> Result<()> {
        let state = &self.receiver.state;
        let _replication = Catalog::lock_replication(state)?;
        let _sync = Catalog::lock_sync(state)?;
        let mut cat = Catalog::open(state)?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let plan = rebuild::Plan::begin(&mut cat, &root, target)?;
        plan.convert(state, &root, &self.directory)?;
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
        plan.finish(&mut cat)?;
        self.local_index.lock().unwrap().clear();
        cat.collect_garbage(state)?;
        Ok(())
    }

    pub(super) fn track_local(&self, entries: &[FileEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let state = &self.receiver.state;
        let saved = self.storage_layout()?;
        let Some(kind) = saved.kind else {
            return Ok(());
        };
        let mut db = blocks::open(state)?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        for entry in entries {
            let file = root.open(&entry.path)?.into_std();
            match kind {
                StorageKind::Files => {
                    blocks::save_head(&mut db, entry, None, saved.options.history_limit)?;
                    blocks::recover_plain(&mut db, entry, file, false)?;
                    if state.join("cache").join(&entry.hash).try_exists()?
                        && hash_file(&root, &entry.path)?.as_ref() == Some(&entry.hash)
                    {
                        cache::retire_plain(state, &db, entry)?;
                    }
                }
                StorageKind::Blocks => {
                    cache::record_packed(state, &mut db, entry, file, saved.options.history_limit)?;
                    remove_verified(&root, state, &entry.path, &entry.hash)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn track_download(&self, entry: &FileEntry, cached: &Path) -> Result<bool> {
        let state = &self.receiver.state;
        let saved = Catalog::open(state)?.storage_config()?;
        match saved.kind {
            Some(StorageKind::Blocks) => {
                let mut db = blocks::open(state)?;
                cache::record_packed(
                    state,
                    &mut db,
                    entry,
                    File::open(cached)?,
                    saved.options.history_limit,
                )?;
                Ok(true)
            }
            Some(StorageKind::Files) => {
                blocks::preserve_before_replace(state, &entry.path, Some(&entry.hash))?;
                Ok(false)
            }
            None => Ok(false),
        }
    }
}

// The caller holds a stable, exclusive file handle until Windows accepts
// the new placeholder identity. A retry after publication is idempotent.
impl FolderReplica {
    /// An online-only file may have no local head yet. Capture its original
    /// revision before accepting the first edit so it remains recoverable.
    pub async fn prepare_edit_base(&self, path: &str, expected: &str) -> Result<()> {
        let state = &self.receiver.state;
        let options = self.storage_layout()?;
        ensure!(options.ready(StorageKind::Blocks), "分块存储尚未就绪");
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
        let current = self.storage_layout()?;
        ensure!(current.ready(StorageKind::Blocks), "分块存储尚未就绪");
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
        let saved = cat.storage_config()?;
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
            cache::ensure_body(state, &entry, file.try_clone()?)?;
            if let Some(root) = plain {
                ensure!(hash_file(root, path)?.as_deref() == old, "本机文件已变化");
                blocks::preserve_before_replace(state, path, Some(&entry.hash))?;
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
            cache::retire_plain(state, &db, &entry)?;
        } else {
            cache::record_packed(state, &mut db, &entry, file, saved.options.history_limit)?;
        }
        cat.accept_local_copies(std::slice::from_ref(&entry))?;
        Ok(hash)
    }
}
