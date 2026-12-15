//! Directory identities travel with NTFS renames. Only a CFAPI completion
//! plus a verified missing path participates in a delete review.
use super::*;
use std::{
    collections::{BTreeSet, HashSet},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
};

const DIRECTORY: &str = "rustsync/directory-id/1";

pub(super) fn directory_id(key: &str) -> Result<Identity> {
    identity(DIRECTORY, key)
}

fn inspect(path: &Path) -> Result<Option<String>> {
    let meta = fs::symlink_metadata(path).map_err(message)?;
    if !meta.is_dir() || meta.is_symlink() || path.canonicalize().map_err(message)? != path {
        return Err(format!("目录已重定向或名称冲突 · {}", path.display()));
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
        return Ok(None);
    }
    let (id, _) = Protected::open(path, CF_OPEN_FILE_FLAG_NONE)?.details()?;
    if &id[..32] != blake3::hash(DIRECTORY.as_bytes()).as_bytes() {
        return Err("文件夹不属于此挂载视图".into());
    }
    Ok(Some(
        blake3::Hash::from_bytes(id[32..].try_into().unwrap()).to_string(),
    ))
}

fn bind(path: &Path) -> Result<String> {
    if let Some(key) = inspect(path)? {
        return Ok(key);
    }
    let handle = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .map_err(message)?;
    let key =
        blake3::hash(format!("{path:?}-{:?}", std::time::SystemTime::now()).as_bytes()).to_string();
    let id = directory_id(&key)?;
    unsafe {
        CfConvertToPlaceholder(
            HANDLE(handle.as_raw_handle()),
            Some(id.as_ptr().cast()),
            64,
            CF_CONVERT_FLAG_MARK_IN_SYNC,
            None,
            None,
        )
    }
    .map_err(message)?;
    Ok(key)
}

impl Connection {
    pub(super) fn flush_directories(
        &self,
        repo: &Repository,
        paths: BTreeSet<String>,
    ) -> Result<()> {
        let saved = repo.folder.projected_directories().map_err(message)?;
        let mut by_id = HashMap::new();
        for (path, (key, version)) in &saved {
            by_id.insert(key, (path, version));
        }
        let mut observed = HashSet::new();
        let mut moves = Vec::new();
        let mut additions = BTreeSet::new();
        for path in &paths {
            if let Some(key) = inspect(&self.root.join(path))? {
                if !observed.insert(key.clone()) {
                    return Err("检测到重复文件夹身份，请核对副本".into());
                }
                if let Some(&(old, version)) = by_id.get(&key) {
                    if old != path {
                        moves.push((old, path, version));
                    }
                    continue;
                }
            }
            additions.insert(path.clone());
        }
        // Collapse the descendant notifications from a single subtree move.
        moves.sort_by_key(|(old, ..)| old.len());
        let mut roots: Vec<(&str, &str, &str)> = Vec::new();
        for (old, path, version) in moves {
            if let Some((src, dst, _)) = roots
                .iter()
                .find(|(src, ..)| old.starts_with(&format!("{src}/")))
            {
                if *path != format!("{dst}{}", &old[src.len()..]) {
                    return Err("子目录同时移到了其他位置，请先恢复后分步操作".into());
                }
                continue;
            }
            if paths.contains(old)
                || (old.to_lowercase() != path.to_lowercase()
                    && self.root.join(old).try_exists().map_err(message)?)
            {
                return Err(format!("原文件夹仍存在，未合并「{old}」"));
            }
            roots.push((old, path, version));
        }
        if !roots.is_empty() {
            self.ctx
                .runtime
                .block_on(repo.folder.move_view_directories(&roots))
                .map_err(message)?;
        }
        if !additions.is_empty() {
            repo.folder
                .create_view_directories(&additions)
                .map_err(message)?;
        }
        Ok(())
    }

    pub(super) fn project_directories(
        &self,
        repo: &Repository,
        live: &BTreeMap<String, String>,
        pending: &BTreeMap<String, String>,
        writable: bool,
    ) -> Result<BTreeMap<String, (String, String)>> {
        let saved = repo.folder.projected_directories().map_err(message)?;
        let mut next = BTreeMap::new();
        for (path, (key, _)) in saved.iter().rev() {
            if live.contains_key(path) {
                continue;
            }
            let full = self.root.join(path);
            if full.try_exists().map_err(message)? && inspect(&full)?.as_ref() == Some(key) {
                fs::remove_dir(&full)
                    .map_err(|e| format!("「{path}」含本地内容或被占用，已保留 · {e}"))?;
            }
        }
        for (path, version) in live {
            if pending.contains_key(path) {
                if let Some(old) = saved.get(path) {
                    next.insert(path.clone(), old.clone());
                }
                continue;
            }
            let full = safe_parent(&self.root, path)?;
            if !full.try_exists().map_err(message)? {
                fs::create_dir(&full).map_err(message)?;
            }
            if writable {
                next.insert(path.clone(), (bind(&full)?, version.clone()));
            }
        }
        Ok(next)
    }
}
