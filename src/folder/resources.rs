//! The shared resource namespace is a signed RS3 view. Never enumerate the working directory.
// Android uses only the create-only file import path, without network services.
#![cfg_attr(target_os = "android", allow(dead_code))]
use super::*;
use crate::{blocks, changes::View, rename};
#[cfg(any(feature = "webdav", feature = "sftp"))]
use std::time::SystemTime;

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub tag: String,
    pub hash: Option<String>,
    #[cfg(any(feature = "webdav", feature = "sftp"))]
    pub size: u64,
    #[cfg(any(feature = "webdav", feature = "sftp"))]
    pub modified: Option<SystemTime>,
}

pub(crate) enum Mutation {
    Put(File),
    Mkdir,
    #[cfg(feature = "webdav")]
    Move(String),
    #[cfg(any(feature = "webdav", all(test, feature = "media-library")))]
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
                #[cfg(any(feature = "webdav", feature = "sftp"))]
                size: 0,
                #[cfg(any(feature = "webdav", feature = "sftp"))]
                modified: None,
            },
        );
    }
    for (path, edit) in &view.pending {
        if let Some(file) = &edit.file {
            entries.insert(
                path.clone(),
                Entry {
                    tag: edit.version_tag(),
                    hash: Some(file.hash.clone()),
                    #[cfg(any(feature = "webdav", feature = "sftp"))]
                    size: file.size,
                    #[cfg(any(feature = "webdav", feature = "sftp"))]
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

/// Parsed JSON is scoped to one replica and keyed by signed revision.
#[cfg(feature = "media-library")]
#[derive(Default)]
pub(super) struct JsonCache {
    records: BTreeMap<String, serde_json::Value>,
    bytes: usize,
}

/// Share one catalog across a bounded request. Local reads never fetch data.
#[cfg(feature = "media-library")]
pub(crate) struct ResourceDocuments<'a> {
    folder: &'a FolderReplica,
    catalog: Catalog,
    peer: crate::network::Peer,
}

#[cfg(feature = "media-library")]
impl ResourceDocuments<'_> {
    fn stat(&self, path: &str, limit: u64) -> Result<Option<(String, FileEntry)>> {
        crate::catalog::validate_path(path)?;
        let head = self.catalog.signed_file(path)?;
        if let Some((_, entry)) = &head {
            ensure!(entry.size <= limit, "文件过大");
        }
        Ok(head)
    }

    pub(crate) fn read(&self, path: &str, limit: u64) -> Result<Option<(String, Vec<u8>)>> {
        use std::io::Read;
        let Some((tag, entry)) = self.stat(path, limit)? else {
            return Ok(None);
        };
        ensure!(
            self.catalog.is_resident(&entry)?,
            "本机版本不一致，请先下载"
        );
        let file = crate::storage::backend(self.catalog.storage_config()?.kind)
            .open_body(&self.folder.receiver.state, &entry)?
            .context("本地文件正文不可用")?;
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == entry.size
                && blake3::hash(&bytes).to_hex().as_str() == entry.hash,
            "本机版本不一致"
        );
        Ok(Some((tag, bytes)))
    }

    pub(crate) fn read_cached_json(
        &self,
        path: &str,
        limit: u64,
        validate: fn(&serde_json::Value) -> Result<()>,
    ) -> Result<Option<(String, serde_json::Value)>> {
        // Even on cache hits, verify residency and bytes first. A local editor
        // may have changed the working copy since the last scan.
        let Some((tag, bytes)) = self.read(path, limit)? else {
            return Ok(None);
        };
        let cache = &self.folder.document_cache;
        let cached = cache.lock().unwrap().records.get(&tag).cloned();
        if let Some(data) = cached {
            validate(&data)?;
            return Ok(Some((tag, data)));
        }
        let data: serde_json::Value = serde_json::from_slice(&bytes)?;
        validate(&data)?;
        const MAX_BYTES: usize = 2 * 1024 * 1024;
        if bytes.len() <= MAX_BYTES {
            let mut cache = cache.lock().unwrap();
            if !cache.records.contains_key(&tag) {
                if cache.records.len() >= 1024 || cache.bytes + bytes.len() > MAX_BYTES {
                    *cache = JsonCache::default();
                }
                cache.bytes += bytes.len();
                cache.records.insert(tag.clone(), data.clone());
            }
        }
        Ok(Some((tag, data)))
    }

    pub(crate) fn put_bytes(
        &self,
        path: &str,
        expected: Option<&str>,
        bytes: &[u8],
    ) -> Result<String> {
        use std::io::{Seek, Write};
        let mut file = self.folder.resource_temp()?;
        file.write_all(bytes)?;
        file.rewind()?;
        self.folder
            .resource_commit(path, expected, Mutation::Put(file))?
            .context("缺少写入版本")
    }

    pub(crate) async fn ensure_local(self, path: &str, limit: u64) -> Result<()> {
        if self.catalog.sync_mode()? == SyncMode::Selective
            && let Some((tag, entry)) = self.stat(path, limit)?
            && !self.catalog.is_resident(&entry)?
        {
            Box::pin(
                self.folder
                    .download_revision(path, false, Some((self.peer, &entry, &tag))),
            )
            .await?;
        }
        Ok(())
    }
}

impl FolderReplica {
    #[cfg(any(feature = "webdav", feature = "sftp", feature = "media-library"))]
    fn resource_catalog(&self) -> Result<(Catalog, crate::network::Peer)> {
        let catalog = Catalog::open(&self.receiver.state)?;
        let (peer, _) = catalog.replica_owner()?.context("需要 RS3 仓库")?;
        ensure!(peer.is_repository(), "需要 RS3 仓库");
        Ok((catalog, peer))
    }

    #[cfg(feature = "media-library")]
    pub(crate) fn resource_documents(&self) -> Result<ResourceDocuments<'_>> {
        let (catalog, peer) = self.resource_catalog()?;
        Ok(ResourceDocuments {
            folder: self,
            catalog,
            peer,
        })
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

    #[cfg(any(
        feature = "webdav",
        feature = "sftp",
        all(test, feature = "media-library")
    ))]
    pub(crate) fn resource_index(&self) -> Result<BTreeMap<String, Entry>> {
        let (cat, _) = self.resource_catalog()?;
        Ok(index(&cat.member_view()?))
    }

    #[cfg(any(feature = "webdav", feature = "media-library"))]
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
        let packed = storage::is_packed(saved.kind);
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
        let put = matches!(&action, Mutation::Put(_));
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
            #[cfg(feature = "webdav")]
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
            #[cfg(any(feature = "webdav", all(test, feature = "media-library")))]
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
        if put {
            return Ok(cat.signed_file(path)?.map(|(tag, _)| tag));
        }
        Ok(index(&cat.member_view()?).remove(path).map(|e| e.tag))
    }
}

#[cfg(all(test, feature = "media-library"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_sidecars_never_occupy_or_evict_the_verified_json_cache() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let receiver = Receiver::open_device(&tmp.path().join("device"))?;
        let directory = tmp.path().join("files");
        fs::create_dir(&directory)?;
        let valid = br#"{"schemaVersion":1,"title":"book"}"#;
        fs::write(directory.join("media.json"), valid)?;
        fs::write(
            directory.join("wrong.media.json"),
            br#"{"schemaVersion":2}"#,
        )?;
        fs::write(
            directory.join("id.media.json"),
            br#"{"schemaVersion":1,"id":42}"#,
        )?;
        let array = format!("[{}0]", "0,".repeat(131_070));
        fs::write(directory.join("array.media.json"), array)?;
        let folder = FolderReplica::open(&receiver, &directory)?;
        folder.initialize_files()?;
        folder.create_repository().await?;
        let book = folder.media_record("media.json", None, None)?;
        let tag = book["version"].as_str().unwrap();
        let paths = ["wrong.media.json", "id.media.json", "array.media.json"].map(str::to_owned);
        for result in folder.media_records(&paths)? {
            assert_eq!(result["error"], "未知资料格式，保留原文件");
        }
        // A cached parse still has to meet the next caller's schema.
        let docs = folder.resource_documents()?;
        assert!(
            docs.read_cached_json("media.json", 1024, |_| anyhow::bail!("wrong schema"))
                .is_err()
        );
        assert_eq!(folder.media_record("media.json", None, None)?, book);
        let cache = folder.document_cache.lock().unwrap();
        assert_eq!(cache.records.len(), 1);
        assert_eq!(cache.records[tag], book["data"]);
        assert_eq!(cache.bytes, valid.len());
        Ok(())
    }

    #[tokio::test]
    async fn bounded_download_rechecks_signed_head_even_for_matching_bytes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let receiver = Receiver::open_device(&tmp.path().join("device"))?;
        let directory = tmp.path().join("files");
        fs::create_dir(&directory)?;
        let folder = FolderReplica::open(&receiver, &directory)?;
        folder.initialize_files()?;
        folder.create_repository().await?;
        let path = "progress.json";
        let reader = folder.resource_documents()?;
        let original = reader.put_bytes(path, None, b"{}")?;
        let (tag, entry) = reader.stat(path, 2)?.unwrap();
        assert_eq!(original, tag);
        assert_eq!(folder.resource_index()?[path].tag, tag);
        assert!(reader.stat(path, 1).is_err());
        folder.resource_commit(path, Some(&tag), Mutation::Delete)?;
        let current = reader.put_bytes(path, None, b"{}")?;
        assert_ne!(current, tag);
        let error =
            Box::pin(folder.download_revision(path, false, Some((reader.peer, &entry, &tag))))
                .await
                .unwrap_err();
        assert!(
            error.to_string().contains("下载期间索引发生变化"),
            "{error:#}"
        );
        assert_eq!(reader.read(path, 2)?, Some((current, b"{}".to_vec())));
        Ok(())
    }
}
