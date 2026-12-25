use super::*;

impl crate::changes::View {
    // Bind a confirmation to signed events (even same-name, same-byte
    // replacements), without sending an extra version map to the UI.
    pub(crate) fn delete_revision(&self) -> String {
        let mut hash = blake3::Hasher::new();
        for change in self.pending.values() {
            hash.update(&change.fingerprint());
        }
        hash.finalize().to_string()
    }
}

fn selected(roots: &BTreeSet<String>, mut path: &str) -> bool {
    loop {
        if roots.contains(path) {
            return true;
        }
        let Some((parent, _)) = path.rsplit_once('/') else {
            return false;
        };
        path = parent;
    }
}

impl FolderReplica {
    /// One signed publication per repository. After the publication a failed
    /// unlink is retried by normal reconciliation against the durable manifest.
    pub fn delete_selection(
        &self,
        roots: &BTreeSet<String>,
        expected: &BTreeMap<String, String>,
        revision: &str,
    ) -> Result<()> {
        ensure!(!roots.is_empty(), "未选择要删除的项目");
        for path in roots {
            crate::catalog::validate_path(path)?;
        }
        let state = &self.receiver.state;
        let _replication = Catalog::lock_replication(state)?;
        let _sync = Catalog::lock_sync(state)?;
        let mut catalog = Catalog::open(state)?;
        let storage = catalog.load_storage()?;
        ensure!(storage.rebuilding.is_none(), "请先完成存储重建");
        let (peer, _) = catalog.replica_owner()?.context("未连接仓库")?;
        ensure!(peer.is_repository(), "批量删除需要 RS3 对等仓库");
        let view = catalog.member_view()?;
        ensure!(
            revision == view.delete_revision(),
            "仓库在确认期间已更新，未删除任何项目，请重新选择"
        );
        let dirs: BTreeSet<_> = view
            .trees()
            .into_keys()
            .filter(|p| selected(roots, p))
            .collect();
        let files: BTreeMap<_, _> = view
            .pending
            .values()
            .filter_map(|change| change.file.as_ref())
            .filter(|f| selected(roots, &f.path))
            .map(|f| (f.path.clone(), f.hash.clone()))
            .collect();
        ensure!(
            files == *expected
                && roots
                    .iter()
                    .all(|p| dirs.contains(p) || files.contains_key(p)),
            "文件列表已变化或包含尚未同步的项目，请同步后重试"
        );

        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let manifest = catalog.materialized_files()?;
        let packed = storage.kind == Some(StorageKind::Blocks);
        let backup = catalog.backup_deleted()?;
        // Reject untracked children and links. Never recursively unlink a
        // directory, even if a child was created during the confirmation.
        for path in &dirs {
            match root.symlink_metadata(path) {
                Ok(meta) => ensure!(
                    meta.is_dir() && root.canonicalize(path)? == Path::new(path),
                    "「{path}」已被替换，未删除"
                ),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
            for entry in root.open_dir(path)?.entries()? {
                let name = entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("「{path}」包含无法识别的文件名"))?;
                let child = format!("{path}/{name}");
                ensure!(
                    dirs.contains(&child) || files.contains_key(&child),
                    "「{child}」尚未同步，已停止整批删除"
                );
            }
        }
        for (path, hash) in &files {
            ensure!(
                manifest.get(path).is_none_or(|h| h == hash),
                "「{path}」尚未完成同步，已停止整批删除"
            );
            match root.symlink_metadata(path) {
                Ok(meta) => ensure!(
                    !packed
                        && meta.is_file()
                        && manifest.contains_key(path)
                        && (crate::catalog::needs_recall(&meta)
                            || hash_file(&root, path)?.as_ref() == Some(hash)),
                    "「{path}」已有本机修改，已停止整批删除"
                ),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        if packed && backup {
            let resident = catalog.resident_files()?;
            let copies = files
                .iter()
                .filter(|(p, h)| resident.get(*p) == Some(*h))
                .map(|(p, h)| (p.clone(), h.clone()))
                .collect();
            crate::snapshots::backup_view_deletes(state, &copies, &dirs)?;
        }
        let edits = files
            .keys()
            .chain(&dirs)
            .map(|p| (p.clone(), None))
            .collect();
        let after = publish_locked(&self.receiver, edits, None)?;
        ensure!(
            !after.iter().any(|f| selected(roots, &f.path)),
            "发现并发更新，已保留，请刷新后检查"
        );
        for path in files.keys() {
            if let Some(previous) = manifest.get(path) {
                self.remove_deleted(&root, &catalog, path, previous, backup && !packed)
                    .with_context(|| {
                        format!("删除已发布，未能清理「{path}」，请在下次同步时重试")
                    })?;
            }
        }
        self.install_directories(&mut catalog, &root, false)?;
        for path in &dirs {
            ensure!(
                !root.try_exists(path)?,
                "删除已发布，但本地目录「{path}」仍存在，请检查文件占用或新内容"
            );
        }
        Ok(())
    }
}
