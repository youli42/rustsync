//! The shared resource namespace is a signed RS3 view. Never enumerate the working directory.
// Android uses only the create-only file import path, without network services.
#![cfg_attr(target_os = "android", allow(dead_code))]
use super::*;
use crate::{blocks, changes::View, rename};
use std::time::SystemTime;

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub tag: String,
    pub hash: Option<String>,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

pub(crate) enum Mutation {
    Put(File),
    Mkdir,
    Move(String),
    Delete,
}

fn index(view: &View) -> BTreeMap<String, Entry> {
    let mut entries = BTreeMap::new();
    for (path, tag) in view.trees() {
        entries.insert(
            path,
            Entry {
                tag,
                hash: None,
                size: 0,
                modified: None,
            },
        );
    }
    for (path, edit) in &view.pending {
        if let Some(file) = &edit.file {
            entries.insert(
                path.clone(),
                Entry {
                    tag: blake3::Hash::from_bytes(edit.fingerprint()).to_string(),
                    hash: Some(file.hash.clone()),
                    size: file.size,
                    modified: file
                        .times
                        .as_ref()
                        .and_then(|t| t.modified)
                        .and_then(|t| t.system_time()),
                },
            );
        }
    }
    entries
}

fn check_target(
    root: &Dir,
    entries: &BTreeMap<String, Entry>,
    path: &str,
    packed: bool,
) -> Result<()> {
    crate::catalog::validate_path(path)?;
    if let Some((parent, _)) = path.rsplit_once('/') {
        ensure!(
            entries.get(parent).is_some_and(|e| e.hash.is_none()),
            "父目录不存在"
        );
        if !packed {
            ensure!(
                root.canonicalize(parent)? == Path::new(parent)
                    && root.symlink_metadata(parent)?.is_dir(),
                "本地父目录已改变"
            );
        }
    }
    if !entries.contains_key(path) {
        ensure!(
            !entries
                .keys()
                .any(|p| p.to_lowercase() == path.to_lowercase()),
            "目标名称冲突"
        );
        ensure!(
            matches!(root.symlink_metadata(path), Err(e) if e.kind()==io::ErrorKind::NotFound),
            "本地目标已存在"
        );
    }
    Ok(())
}

impl FolderReplica {
    #[cfg(feature = "media-library")]
    pub(crate) fn resource_catalog(&self) -> Result<Catalog> {
        let catalog = Catalog::open(&self.receiver.state)?;
        ensure!(
            catalog
                .replica_owner()?
                .is_some_and(|(peer, _)| peer.is_repository()),
            "需要 RS3 仓库"
        );
        Ok(catalog)
    }

    #[cfg(feature = "media-library")]
    pub(crate) fn read_small_resource(
        &self,
        cat: &Catalog,
        path: &str,
        limit: u64,
    ) -> Result<Option<(String, Vec<u8>)>> {
        use std::io::Read;
        let Some((tag, entry)) = cat.signed_file(path)? else {
            return Ok(None);
        };
        ensure!(entry.size <= limit, "文件过大");
        ensure!(cat.is_resident(&entry)?, "本机版本不一致，请先下载");
        let file = if cat.storage_config()?.kind == Some(StorageKind::Blocks) {
            blocks::cached(&self.receiver.state, &entry)?
                .context("本地分块不可用")?
                .into_file()
        } else {
            let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
            let meta = root.symlink_metadata(path)?;
            ensure!(
                meta.is_file()
                    && !crate::catalog::needs_recall(&meta)
                    && root.canonicalize(path)? == Path::new(path),
                "本机文件不可用"
            );
            root.open(path)?.into_std()
        };
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == entry.size
                && blake3::hash(&bytes).to_hex().as_str() == entry.hash,
            "本机版本不一致"
        );
        Ok(Some((tag, bytes)))
    }

    #[cfg(feature = "media-library")]
    pub(crate) async fn ensure_small_resource(&self, path: &str, limit: u64) -> Result<()> {
        let catalog = Catalog::open(&self.receiver.state)?;
        if catalog.sync_mode()? != SyncMode::Selective {
            return Ok(());
        }
        let Some((peer, entry)) = catalog.find_file(path)? else {
            return Ok(());
        };
        ensure!(peer.is_repository(), "需要 RS3 仓库");
        ensure!(entry.size <= limit, "进度文件过大");
        if !catalog.is_resident(&entry)? {
            Box::pin(self.download_revision(path, false, Some((peer, &entry)))).await?;
        }
        Ok(())
    }

    /// Import only into an existing repository directory. A stale selection
    /// or an existing local/remote file must never turn into an overwrite.
    pub fn import_file(&self, directory: &str, name: &str, file: File) -> Result<()> {
        ensure!(!name.contains(['/', '\\']), "文件名不能包含路径");
        let path = if directory.is_empty() {
            name.to_owned()
        } else {
            format!("{directory}/{name}")
        };
        crate::catalog::validate_path(&path)?;
        ensure!(file.metadata()?.is_file(), "请选择普通文件");
        self.resource_commit(&path, None, Mutation::Put(file))?;
        Ok(())
    }

    pub fn create_directory(&self, directory: &str, name: &str) -> Result<()> {
        ensure!(!name.contains(['/', '\\']), "文件夹名不能包含路径");
        let path = if directory.is_empty() {
            name.to_owned()
        } else {
            format!("{directory}/{name}")
        };
        crate::catalog::validate_path(&path)?;
        self.resource_commit(&path, None, Mutation::Mkdir)?;
        Ok(())
    }

    /// Read the current catalog revision without opening or hydrating the file.
    pub fn indexed_hash(&self, path: &str) -> Result<String> {
        Ok(Catalog::open(&self.receiver.state)?.lookup(path)?.1.hash)
    }

    pub fn verify_indexed_files<'a>(
        &self,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<()> {
        Catalog::read_only(&self.receiver.state)?.verify_files(files)
    }

    pub(crate) fn resource_index(&self) -> Result<BTreeMap<String, Entry>> {
        let cat = Catalog::open(&self.receiver.state)?;
        ensure!(
            cat.replica_owner()?
                .is_some_and(|(peer, _)| peer.is_repository()),
            "需要 RS3 仓库"
        );
        Ok(index(&cat.member_view()?))
    }

    pub(crate) fn resource_temp(&self) -> Result<File> {
        Ok(tempfile::tempfile_in(&self.receiver.state)?)
    }

    // Compare the signed event (including ancestry), not just bytes, after
    // streaming the upload. A delete/recreate with identical bytes is stale.
    pub(crate) fn resource_commit(
        &self,
        path: &str,
        expected: Option<&str>,
        action: Mutation,
    ) -> Result<Option<String>> {
        let state = &self.receiver.state;
        let _guard = Catalog::lock_replication(state)?;
        let _sync = Catalog::lock_sync(state)?;
        let mut cat = Catalog::open(state)?;
        rename::recover(&cat, state, &self.directory)?;
        let saved = cat.load_storage()?;
        ensure!(
            saved.rebuilding.is_none() && saved.kind.is_some() && saved.view_deletes.is_empty(),
            "本机仓库尚未就绪"
        );
        let packed = saved.kind == Some(StorageKind::Blocks);
        let (peer, replica) = cat.replica_owner()?.context("仓库已移除")?;
        ensure!(peer.is_repository(), "需要 RS3 仓库");
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let entries = index(&cat.member_view()?);
        let current = entries.get(path);
        if expected.is_none() {
            ensure!(current.is_none(), "已存在同名文件或目录，请改名后重试");
        }
        ensure!(current.map(|e| e.tag.as_str()) == expected, "版本已变化");
        check_target(&root, &entries, path, packed)?;
        let prefix = format!("{path}/");
        let inside = |p: &str| p == path || p.starts_with(&prefix);
        let mut files = BTreeMap::new();
        let mut dirs = BTreeSet::new();
        let mut tree = BTreeMap::new();
        for (name, item) in entries.iter().filter(|(p, _)| inside(p)) {
            let suffix = &name[path.len()..];
            if let Some(hash) = &item.hash {
                files.insert(name.clone(), hash.clone());
                tree.insert(suffix.to_owned(), hash.clone());
            } else {
                dirs.insert(name.clone());
                tree.insert(format!("{suffix}/"), String::new());
            }
        }
        if current.is_some() {
            if packed {
                let db = blocks::open(state)?;
                for (name, hash) in &files {
                    let entry = cat.lookup(name)?.1;
                    ensure!(entry.hash == *hash, "索引已变化");
                    blocks::verify_packed_head(&db, &entry)?;
                    ensure!(
                        matches!(root.symlink_metadata(name),Err(e) if e.kind()==io::ErrorKind::NotFound),
                        "本地文件尚未同步"
                    );
                }
            } else {
                ensure!(
                    rename::tree_digest(&root, path)? == rename::digest(&tree)?,
                    "存在未同步或未下载的内容"
                );
                let local = cat
                    .replica_index(replica.ticket.share)?
                    .1
                    .into_iter()
                    .filter(|e| inside(&e.path))
                    .collect::<Vec<_>>();
                self.track_local(&local)?;
            }
        }
        // Directory installation during a normal sync covers the entire repo.
        // Here only touch the subtree explicitly authorized by this request.
        match action {
            Mutation::Put(file) => {
                ensure!(dirs.is_empty(), "目标是文件夹");
                self.commit_file_locked(
                    path,
                    current.and_then(|e| e.hash.as_deref()),
                    file,
                    (!packed).then_some(&root),
                )?;
            }
            Mutation::Mkdir => {
                ensure!(current.is_none(), "目录已存在");
                if !packed {
                    root.create_dir(path)?;
                }
                publish_tree_locked(
                    &self.receiver,
                    BTreeMap::new(),
                    &BTreeSet::from([path.to_owned()]),
                    None,
                )?;
                cat.update_storage(|s| {
                    s.managed_dirs.insert(path.to_owned());
                })?;
            }
            Mutation::Move(target) => {
                ensure!(
                    current.is_some() && !entries.contains_key(&target),
                    "禁止覆盖"
                );
                check_target(&root, &entries, &target, packed)?;
                rename::execute_locked(&self.receiver, &self.directory, &[(path, &target, None)])?;
                if !dirs.is_empty() {
                    cat.update_storage(|s| {
                        for name in &dirs {
                            s.managed_dirs.remove(name);
                            s.managed_dirs
                                .insert(format!("{target}{}", &name[path.len()..]));
                        }
                    })?;
                }
            }
            Mutation::Delete => {
                ensure!(current.is_some(), "路径不存在");
                if packed {
                    crate::snapshots::backup_view_deletes(state, &files, &dirs)?;
                }
                let edits = files
                    .keys()
                    .chain(dirs.iter())
                    .map(|p| (p.clone(), None))
                    .collect();
                publish_locked(&self.receiver, edits, None)?;
                for (name, hash) in files {
                    self.remove_deleted(&root, &cat, &name, &hash, !packed)?;
                }
                if !dirs.is_empty() {
                    for name in dirs.iter().rev() {
                        if !packed && root.canonicalize(name).is_ok_and(|p| p == Path::new(name)) {
                            // Never recurse into untracked files or late edits.
                            let _ = root.remove_dir(name);
                        }
                    }
                    cat.update_storage(|s| s.managed_dirs.retain(|p| !dirs.contains(p)))?;
                }
            }
        }
        if !packed {
            let files = cat.replica_index(replica.ticket.share)?.1;
            external::remember(&cat, &root, &files, false)?;
        }
        Ok(index(&cat.member_view()?).remove(path).map(|e| e.tag))
    }
}
