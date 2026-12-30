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
/// Read only local metadata. The signed revision guards the subsequent write.
impl FolderReplica {
    pub fn media_record(
        &self,
        path: &str,
        expected: Option<&str>,
        patch: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        use serde_json::{Value, json};
        use std::io::{Read, Seek, Write};
        crate::catalog::validate_path(path)?;
        let name = path.rsplit('/').next().unwrap();
        ensure!(
            name == "media.json" || name.ends_with(".media.json"),
            "资料文件名无效"
        );
        let entry = self.resource_index()?.remove(path);
        let tag = entry.as_ref().map(|e| e.tag.as_str());
        let mut data = if let Some(e) = entry.as_ref() {
            ensure!(e.size <= 262144, "资料过大");
            let mut bytes = Vec::new();
            self.open_download(path)?
                .take(262145)
                .read_to_end(&mut bytes)?;
            ensure!(
                Some(blake3::hash(&bytes).to_string()) == e.hash,
                "本机版本不一致"
            );
            let value: Value = serde_json::from_slice(&bytes)?;
            ensure!(
                value["schemaVersion"] == 1 && value["id"].as_str().is_some_and(|s| !s.is_empty()),
                "未知资料格式，保留原文件"
            );
            value
        } else {
            Value::Null
        };
        let Some(patch) = patch else {
            return Ok(json!({"data":data,"version":tag}));
        };
        ensure!(tag == expected, "版本冲突，已保留本机草稿与仓库版本");
        if data.is_null() {
            let id = patch["id"].as_str().context("缺少 ID")?;
            ensure!(id.len() == 36, "无效 ID");
            data = json!({"schemaVersion":1,"id":id});
        }
        ensure!(data["id"] == patch["id"], "作品 ID 已变化");
        for (key, v) in patch.as_object().context("资料无效")? {
            match key.as_str() {
                "id" => continue,
                "title" | "type" | "summary" => ensure!(v.is_string(), "无效文本"),
                "aliases" | "authors" | "tags" | "relatedIds" => ensure!(
                    v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
                    "无效列表"
                ),
                "coverHidden" => ensure!(v.is_boolean(), "无效封面选项"),
                "illustrations" => {
                    let map = v.as_object().context("无效插图映射")?;
                    for (chapter, paths) in map {
                        crate::catalog::validate_path(chapter)?;
                        let items = paths.as_array().context("无效插图列表")?;
                        ensure!(items.len() <= 32, "每章最多 32 张插图");
                        for item in items {
                            crate::catalog::validate_path(item.as_str().context("无效插图路径")?)?;
                        }
                    }
                }
                "cover" | "illustration" | "chapterFile" => {
                    let p = v.as_str().context("无效路径")?;
                    if !p.is_empty() {
                        crate::catalog::validate_path(p)?;
                        ensure!(!p.contains([':', '\\']), "仅支持相对路径");
                    }
                }
                _ => anyhow::bail!("不支持的资料字段"),
            }
            if data[key] != *v {
                ensure!(
                    !data["lockedFields"]
                        .as_array()
                        .is_some_and(|fields| fields.iter().any(|f| f == key)),
                    "字段已锁定"
                );
                data[key] = v.clone();
            }
        }
        let bytes = serde_json::to_vec_pretty(&data)?;
        ensure!(bytes.len() <= 262144, "资料过大");
        let mut file = self.resource_temp()?;
        file.write_all(&bytes)?;
        file.rewind()?;
        let version = self.resource_commit(path, expected, Mutation::Put(file))?;
        Ok(json!({"data":data,"version":version}))
    }
}

/// Personal reading positions live in a separately selected repository, never in media.json.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ReadingPosition {
    pub work: String,
    pub device: String,
    pub chapter: String,
    pub hash: String,
    pub page: u32,
    pub scroll: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    pub member: Option<String>,
    pub time: u64,
}

impl FolderReplica {
    pub fn reading_position(
        &self,
        work: &str,
        device: &str,
        expected: Option<&str>,
        update: Option<ReadingPosition>,
    ) -> Result<serde_json::Value> {
        use serde_json::json;
        use std::io::{Read, Seek, Write};
        for id in [work, device] {
            ensure!(
                id.len() == 36
                    && id
                        .bytes()
                        .enumerate()
                        .all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) {
                            b == b'-'
                        } else {
                            b.is_ascii_hexdigit()
                        }),
                "无效的续读标识"
            );
        }
        let path = format!("rs-read-{work}-{device}.json");
        let validate = |p: &ReadingPosition| -> Result<()> {
            ensure!(
                p.work == work && p.device == device && p.time < 9007199254740991,
                "续读标识不一致"
            );
            if let Some(offset) = p.offset {
                let start = u64::from(p.page) * 4096;
                ensure!(
                    offset >= start.saturating_sub(3) && offset < start + 4096,
                    "无效的正文位置"
                );
            }
            crate::catalog::validate_path(&p.chapter)?;
            crate::catalog::validate_hash(&p.hash)?;
            if let Some(name) = &p.member {
                crate::catalog::validate_path(name)?;
            }
            Ok(())
        };
        let entry = self.resource_index()?.remove(&path);
        let tag = entry.as_ref().map(|e| e.tag.as_str());
        let current = if let Some(e) = entry.as_ref() {
            ensure!(e.size <= 16384, "进度文件过大");
            let mut bytes = Vec::new();
            self.open_download(&path)?
                .take(16385)
                .read_to_end(&mut bytes)?;
            ensure!(
                Some(blake3::hash(&bytes).to_string()) == e.hash,
                "进度文件已变化"
            );
            let saved: ReadingPosition = serde_json::from_slice(&bytes)?;
            validate(&saved)?;
            Some(saved)
        } else {
            None
        };
        let Some(position) = update else {
            return Ok(json!({"version":tag,"data":current}));
        };
        ensure!(tag == expected, "进度已变化，请重新加载");
        validate(&position)?;
        let bytes = serde_json::to_vec(&position)?;
        ensure!(bytes.len() <= 16384, "进度文件过大");
        let mut file = self.resource_temp()?;
        file.write_all(&bytes)?;
        file.rewind()?;
        let version = self.resource_commit(&path, expected, Mutation::Put(file))?;
        Ok(json!({"version":version,"data":position}))
    }
}
