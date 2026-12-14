//! Operations from a writable Explorer projection. A missing placeholder is
//! never a deletion request. Only the provider submits explicit completions.
use super::*;

type Requests = BTreeMap<String, String>;

fn packed(catalog: &Catalog) -> Result<Storage> {
    let s = catalog.load_storage()?;
    ensure!(
        s.kind == Some(StorageKind::Blocks) && s.rebuilding.is_none(),
        "分块仓库尚未就绪"
    );
    Ok(s)
}

fn revision(view: &crate::changes::View, path: &str, hash: &str) -> String {
    let fingerprint = view
        .pending
        .get(path)
        .map(|event| event.fingerprint())
        .unwrap_or_default();
    format!("{hash}-{}", blake3::Hash::from_bytes(fingerprint))
}

fn missing(root: &Dir, path: &str) -> Result<bool> {
    crate::catalog::validate_path(path)?;
    match root.symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}

impl FolderReplica {
    /// A move must remain serveable even if the old name disappears on all
    /// peers. Deletions need a verified local copy for the recycle bin.
    async fn ensure_view_copy(&self, path: &str, hash: &str) -> Result<()> {
        let cat = Catalog::open(&self.receiver.state)?;
        packed(&cat)?;
        let entry = cat.lookup(path)?.1;
        ensure!(entry.hash == hash, "文件版本已变化，请重新检查");
        if !cat.is_resident(&entry)? {
            self.download(path)
                .await
                .context("需先取得完整副本，操作已暂停")?;
        }
        Ok(())
    }

    pub async fn move_view_file(&self, source: &str, destination: &str, hash: &str) -> Result<()> {
        crate::catalog::validate_path(source)?;
        crate::catalog::validate_path(destination)?;
        self.ensure_view_copy(source, hash).await?;
        crate::rename::execute_checked(
            &self.receiver,
            &self.directory,
            source,
            destination,
            Some(hash),
        )
    }

    pub fn view_moves(&self) -> Result<BTreeMap<String, (String, String)>> {
        Ok(Storage::load(&self.receiver.state)?.view_moves)
    }

    pub fn finish_view_moves(&self) -> Result<()> {
        if !self.view_moves()?.is_empty() {
            Storage::update(&self.receiver.state, |s| s.view_moves.clear())?;
        }
        Ok(())
    }

    pub fn view_deletes(&self) -> Result<Requests> {
        Ok(Storage::load(&self.receiver.state)?.view_deletes)
    }

    /// Bind approval to the signed revision as well as its bytes. A replacement
    /// or cancelled/repeated deletion invalidates an old confirmation dialog.
    pub fn observe_view_deletes(&self, mount: &Path, reported: &Requests) -> Result<Requests> {
        let state = &self.receiver.state;
        let _guard = Catalog::lock_replication(state)?;
        let mut cat = Catalog::open(state)?;
        let pending = packed(&cat)?.view_deletes;
        if pending.is_empty() && reported.is_empty() {
            return Ok(pending);
        }
        let root = Dir::open_ambient_dir(mount, ambient_authority())?;
        let changes = cat.member_view()?;
        let mut next = BTreeMap::new();
        let (_, replica) = cat.replica_owner()?.context("未连接仓库")?;
        for file in cat.replica_index(replica.ticket.share)?.1 {
            let path = &file.path;
            if !pending.contains_key(path) && !reported.contains_key(path) {
                continue;
            }
            if !missing(&root, path)? {
                continue;
            }
            let tag = revision(&changes, path, &file.hash);
            if let Some(token) = pending.get(path).filter(|t| t.starts_with(&tag)) {
                next.insert(path.clone(), token.clone());
            } else if reported.get(path) == Some(&file.hash) {
                next.insert(
                    path.clone(),
                    format!("{tag}-{}", iroh::SecretKey::generate().public()),
                );
            }
        }
        if next != pending {
            cat.update_storage(|s| s.view_deletes = next.clone())?;
        }
        Ok(next)
    }

    pub async fn resolve_view_deletes(
        &self,
        mount: &Path,
        expected: &Requests,
        delete: bool,
    ) -> Result<()> {
        ensure!(
            !expected.is_empty() && self.view_deletes()? == *expected,
            "待处理文件已变化，请重新确认"
        );
        let state = &self.receiver.state;
        if delete {
            for (path, ticket) in expected {
                let (hash, _) = ticket.split_once('-').context("删除记录无效")?;
                self.ensure_view_copy(path, hash).await?;
            }
        }
        let _guard = Catalog::lock_replication(state)?;
        let _sync = Catalog::lock_sync(state)?;
        let mut cat = Catalog::open(state)?;
        ensure!(
            packed(&cat)?.view_deletes == *expected,
            "待处理文件已变化，请重新确认"
        );
        if !delete {
            return cat.update_storage(|s| s.view_deletes.clear());
        }
        let root = Dir::open_ambient_dir(mount, ambient_authority())?;
        let work = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let changes = cat.member_view()?;
        let mut verified = BTreeMap::new();
        for (path, ticket) in expected {
            let (peer, entry) = cat.lookup(path)?;
            ensure!(
                peer.is_repository() && ticket.starts_with(&revision(&changes, path, &entry.hash)),
                "「{path}」已有其他版本，取消删除"
            );
            ensure!(
                missing(&root, path)? && missing(&work, path)?,
                "「{path}」已重新出现，取消删除"
            );
            verified.insert(path.clone(), entry.hash);
        }
        // A failed backup aborts the whole publication. Even when ordinary
        // deletion backup is disabled, Explorer deletes always get a safety copy.
        crate::snapshots::backup_view_deletes(state, &verified)?;
        for path in verified.keys() {
            ensure!(
                missing(&root, path)? && missing(&work, path)?,
                "「{path}」已重新出现，取消删除"
            );
        }
        let after = publish_locked(
            &self.receiver,
            verified.keys().map(|p| (p.clone(), None)).collect(),
            None,
        )?;
        for (path, hash) in &verified {
            if !after.iter().any(|f| &f.path == path) {
                self.remove_deleted(&work, &cat, path, hash, false)?;
            }
        }
        cat.update_storage(|s| s.view_deletes.clear())?;
        ensure!(
            !after.iter().any(|f| expected.contains_key(&f.path)),
            "并发变更已保留，请刷新后检查"
        );
        Ok(())
    }
}
