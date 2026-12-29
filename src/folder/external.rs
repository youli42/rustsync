//! Evidence for edits made outside the app. The signed index alone isn't
//! evidence that a file was ever present in this particular working tree.
use super::*;
use crate::changes::View;

#[derive(Serialize, Deserialize)]
struct Observed {
    object: String,
    version: String,
    family: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Baseline {
    #[cfg(windows)]
    #[serde(default)]
    nested_verified: bool,
    root: String,
    paths: BTreeMap<String, Observed>,
}

fn baseline(cat: &Catalog) -> Result<Option<Baseline>> {
    let saved: Option<Baseline> = cat
        .working_copy()?
        .map(|s| serde_json::from_str(&s))
        .transpose()?;
    #[cfg(windows)]
    let saved = saved.map(|mut prior| {
        // Older Windows scans could retain stale deep paths indefinitely.
        // Discard their evidence, including on incremental refreshes.
        if !prior.nested_verified {
            prior.paths.retain(|path, _| path.matches('/').count() < 2);
            prior.nested_verified = true;
        }
        prior
    });
    Ok(saved)
}

// Commit this before the filesystem removal. A crash inside release_checked
// can roll its SQL transaction back, but cannot roll the filesystem back.
pub(super) fn before_release(cat: &Catalog, path: &str) -> Result<()> {
    if let Some(mut saved) = baseline(cat)?
        && saved.paths.remove(path).is_some()
    {
        cat.remember_working_copy(&serde_json::to_string(&saved)?)?;
    }
    Ok(())
}

#[cfg(windows)]
fn object(root: &Dir, path: &str, directory: bool) -> Option<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    fn identify(handle: &impl AsRawHandle) -> Option<String> {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle and output struct live throughout the call.
        if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
            return None;
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        (index != 0).then(|| {
            format!(
                "{:x}:{index:x}:{:x}:{:x}",
                info.dwVolumeSerialNumber,
                info.ftCreationTime.dwHighDateTime,
                info.ftCreationTime.dwLowDateTime
            )
        })
    }
    if path.is_empty() {
        identify(root)
    } else if directory {
        identify(&root.open_dir(path).ok()?)
    } else {
        identify(&root.open(path).ok()?)
    }
}

#[cfg(unix)]
fn object(root: &Dir, path: &str, _: bool) -> Option<String> {
    use cap_std::fs::MetadataExt;
    let meta = if path.is_empty() {
        root.dir_metadata().ok()?
    } else {
        root.symlink_metadata(path).ok()?
    };
    let birth = meta
        .created()
        .ok()
        .and_then(|t| t.into_std().duration_since(std::time::UNIX_EPOCH).ok())
        .map(|t| t.as_nanos());
    Some(format!("{}:{}:{birth:?}", meta.dev(), meta.ino()))
}

#[cfg(not(any(unix, windows)))]
fn object(_: &Dir, _: &str, _: bool) -> Option<String> {
    None
}

// 手动下载到下一轮扫描之间也可能发生改名或删除，只更新这一条基线。
pub(super) fn remember_download(cat: &Catalog, root: &Dir, entry: &FileEntry) -> Result<()> {
    if cat.storage_config()?.kind != Some(StorageKind::Files) {
        return Ok(());
    }
    let Some(mut prior) = baseline(cat)? else {
        return Ok(());
    };
    if object(root, "", true).as_ref() != Some(&prior.root) {
        return Ok(());
    }
    let view = cat.member_view()?;
    if let Some(change) = view.pending.get(&entry.path)
        && change.file.as_ref().is_some_and(|f| f.hash == entry.hash)
        && let Some(id) = object(root, &entry.path, false)
    {
        prior.paths.insert(
            entry.path.clone(),
            Observed {
                object: id,
                version: hex(change.fingerprint()),
                family: Some(hex(change.identity())),
            },
        );
        cat.remember_working_copy(&serde_json::to_string(&prior)?)?;
    }
    Ok(())
}

fn hex(id: [u8; 32]) -> String {
    blake3::Hash::from_bytes(id).to_string()
}

pub(super) fn remember(cat: &Catalog, root: &Dir, entries: &[FileEntry], scan: bool) -> Result<()> {
    let Some(id) = object(root, "", true) else {
        return cat.clear_working_copy();
    };
    let view = cat.member_view()?;
    let saved = cat.load_storage()?;
    let resident = cat.resident_files()?;
    let mut next = Baseline {
        #[cfg(windows)]
        nested_verified: true,
        root: id,
        paths: BTreeMap::new(),
    };
    let previous = baseline(cat)?;
    let selective = cat.sync_mode()? == SyncMode::Selective;
    let mut observe = |path: &str, version: String, family: Option<String>| {
        if selective && saved.should_release(path) && family.is_some() {
            return;
        }
        let directory = family.is_none();
        let prior = previous
            .as_ref()
            .filter(|b| b.root == next.root)
            .and_then(|b| b.paths.get(path))
            .filter(|node| node.version == version);
        let id = prior
            .filter(|_| !scan)
            .map(|n| n.object.clone())
            .or_else(|| {
                let meta = match root.symlink_metadata(path) {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        return None;
                    }
                    Err(_) => return None,
                };
                if meta.is_symlink()
                    || meta.is_dir() != directory
                    || (!directory && (!meta.is_file() || crate::catalog::needs_recall(&meta)))
                {
                    return None;
                }
                object(root, path, directory)
            });
        if let Some(object) = id {
            next.paths.insert(
                path.to_owned(),
                Observed {
                    object,
                    version,
                    family,
                },
            );
        }
    };
    for entry in entries {
        if resident.get(&entry.path) == Some(&entry.hash)
            && let Some(edit) = view.pending.get(&entry.path)
            && edit.file.as_ref().is_some_and(|f| f.hash == entry.hash)
        {
            observe(
                &entry.path,
                hex(edit.fingerprint()),
                Some(hex(edit.identity())),
            );
        }
    }
    for (path, version) in view.trees() {
        if saved.managed_dirs.contains(&path) {
            observe(&path, version, None);
        }
    }
    if saved.rebuilding.is_none() {
        cat.remember_working_copy(&serde_json::to_string(&next)?)?;
    }
    Ok(())
}

// A skipped scan entry, an inaccessible parent, a placeholder or a redirected
// directory is not a removal. Check every component, including at commit.
fn absent(root: &Dir, path: &str, prior: &Baseline) -> Result<bool> {
    crate::catalog::validate_path(path)?;
    let mut part = PathBuf::new();
    let mut end = 0;
    for name in path.split('/') {
        part.push(name);
        end += name.len() + 1;
        match root.symlink_metadata(&part) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e.into()),
            Ok(m) if !m.is_dir() || m.is_symlink() || root.canonicalize(&part)? != part => {
                return Ok(false);
            }
            Ok(_) => {
                // A mount can disappear and expose an empty directory at
                // the same path. Its children weren't individually deleted.
                let parent = &path[..end - 1];
                if prior.paths.get(parent).is_none_or(|observed| {
                    observed.family.is_some()
                        || object(root, parent, true).as_ref() != Some(&observed.object)
                }) {
                    return Ok(false);
                }
            }
        }
    }
    Ok(false)
}

#[derive(Default)]
pub(super) struct Plan {
    pub removed: BTreeSet<String>,
    pub moves: BTreeMap<String, String>,
    checks: BTreeMap<String, (String, bool)>,
    deleted: Vec<FileEntry>,
    online: Vec<FileEntry>,
    baseline: Option<Baseline>,
}

impl Plan {
    pub fn prepare(
        folder: &FolderReplica,
        cat: &Catalog,
        view: &View,
        root: &Dir,
        dirs: &BTreeSet<String>,
        edits: &mut BTreeMap<String, Option<FileEntry>>,
        complete: bool,
    ) -> Result<Self> {
        let mut plan = Self::default();
        let saved = cat.load_storage()?;
        if saved.kind == Some(StorageKind::Blocks) || saved.rebuilding.is_some() {
            return Ok(plan);
        }
        if cat.sync_mode()? == SyncMode::Selective {
            if complete && saved.kind == Some(StorageKind::Files) {
                let Some(prior) = baseline(cat)? else {
                    return Ok(plan);
                };
                if object(root, "", true).as_ref() != Some(&prior.root) {
                    return Ok(plan);
                }
                let local = folder.local_index.lock().unwrap();
                for (path, hash) in cat.resident_files()? {
                    if !local.contains_key(&path)
                        && !saved.should_release(&path)
                        && let Some(file) = view.pending.get(&path).and_then(|c| c.file.as_ref())
                        && hash == file.hash
                        && prior.paths.get(&path).is_some_and(|old| {
                            old.version == hex(view.pending[&path].fingerprint())
                                && old.family == Some(hex(view.pending[&path].identity()))
                        })
                        && absent(root, &path, &prior)?
                    {
                        plan.online.push(file.clone());
                    }
                }
                plan.baseline = Some(prior);
            }
            return Ok(plan);
        }
        let Some(prior) = baseline(cat)? else {
            return Ok(plan);
        };
        if object(root, "", true).as_ref() != Some(&prior.root) {
            return Ok(plan);
        }
        let resident = cat.resident_files()?;
        let trees = view.trees();
        let mut targets = BTreeMap::new();
        let mut duplicates = BTreeSet::new();
        let mut known = BTreeSet::new();
        for node in prior.paths.values() {
            if !known.insert(&node.object) {
                duplicates.insert(node.object.clone());
            }
        }
        for (path, directory) in edits
            .keys()
            .map(|p| (p, false))
            .chain(dirs.iter().map(|p| (p, true)))
        {
            if !prior.paths.contains_key(path)
                && !trees.contains_key(path)
                && !view.pending.get(path).is_some_and(|c| c.file.is_some())
                && let Some(id) = object(root, path, directory)
                && targets
                    .insert(id.clone(), (path.clone(), directory))
                    .is_some()
            {
                duplicates.insert(id);
            }
        }
        let local = folder.local_index.lock().unwrap();
        let mut moved_dirs = BTreeMap::new();
        for (path, old) in &prior.paths {
            if local.contains_key(path) || dirs.contains(path) {
                continue;
            }
            let file = view.pending.get(path).and_then(|c| c.file.as_ref());
            let directory = old.family.is_none();
            if directory {
                if trees.get(path) != Some(&old.version) || !saved.managed_dirs.contains(path) {
                    continue;
                }
            } else {
                let Some(file) = file else { continue };
                if resident.get(path) != Some(&file.hash)
                    || hex(view.pending[path].fingerprint()) != old.version
                {
                    continue;
                }
            }
            let target = targets
                .get(&old.object)
                .filter(|(_, dir)| *dir == directory && !duplicates.contains(&old.object))
                .map(|(to, _)| (to.clone(), old.object.clone()))
                .or_else(|| {
                    // Editors often save by replacing a file. Inside a verified
                    // moved parent, the unchanged relative name still identifies
                    // that edit, unless another tracked object moved there.
                    let (parent, name) = path.rsplit_once('/')?;
                    let dest = format!("{}/{name}", moved_dirs.get(parent)?);
                    if directory || edits.get(&dest)?.is_none() || prior.paths.contains_key(&dest) {
                        return None;
                    }
                    let id = object(root, &dest, false)?;
                    (!known.contains(&id) && !duplicates.contains(&id)).then_some((dest, id))
                });
            if !absent(root, path, &prior)?
                && !target
                    .as_ref()
                    .is_some_and(|(to, _)| path.to_lowercase() == to.to_lowercase())
            {
                continue;
            }
            if let Some((to, id)) = target {
                if directory {
                    moved_dirs.insert(path.as_str(), to.clone());
                }
                plan.moves.insert(to.clone(), path.clone());
                plan.checks.insert(to, (id, directory));
            } else if let Some(file) = file {
                plan.deleted.push(file.clone());
            }
            ensure!(complete, "本地目录扫描不完整，已暂停同步删除和改名");
            plan.removed.insert(path.clone());
            edits.insert(path.clone(), None);
        }
        plan.baseline = Some(prior);
        Ok(plan)
    }

    // External edits have already displaced the working bytes. Ask peers
    // before publishing, while their signed index may still serve the old file.
    pub async fn preserve_plain(
        &self,
        folder: &FolderReplica,
        entries: &[FileEntry],
        edits: &BTreeMap<String, Option<FileEntry>>,
        backup: bool,
    ) -> Result<()> {
        let state = &folder.receiver.state;
        let mut catalog = Catalog::open(state)?;
        let history = catalog.load_storage()?.options.history_limit > 0;
        if !backup && !history {
            return Ok(());
        }
        let peer = catalog.source()?.context("未连接仓库")?;
        let root = Dir::open_ambient_dir(&folder.directory, ambient_authority())?;
        let destinations: BTreeMap<_, _> = self.moves.iter().map(|(to, from)| (from, to)).collect();
        let mut db = crate::blocks::open(state)?;
        // 新路径尚未登记为本地副本。只借用经校验的正文，绝不据此迁移文件身份。
        let mut candidates = BTreeMap::new();
        for entry in edits.values().flatten() {
            candidates
                .entry(&entry.hash)
                .or_insert_with(Vec::new)
                .push(&entry.path);
        }
        let scanned_body = |old: &FileEntry| -> Result<Option<File>> {
            for path in candidates.get(&old.hash).into_iter().flatten() {
                if let Some(file) = crate::catalog::working_body(state, path, &old.hash, old.size)?
                {
                    return Ok(Some(file));
                }
            }
            Ok(None)
        };
        let selective = catalog.sync_mode()? == SyncMode::Selective;
        for old in entries {
            let Some(edit) = edits.get(&old.path) else {
                // 按需同步不能把缺失当作删除。保留旧版本，但不恢复旧路径。
                if selective
                    && history
                    && candidates.contains_key(&old.hash)
                    && catalog.is_resident(old)?
                    && root
                        .symlink_metadata(&old.path)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    && let Some(body) = scanned_body(old)?
                {
                    crate::blocks::recover_plain(&mut db, old, body, true)?;
                }
                continue;
            };
            let next = destinations.get(&old.path).copied().unwrap_or(&old.path);
            let deleted = edit.is_none() && next == &old.path;
            if (!history && !(deleted && backup))
                || edits
                    .get(next)
                    .and_then(Option::as_ref)
                    .is_some_and(|e| e.hash == old.hash)
                || !catalog.is_resident(old)?
            {
                continue;
            }
            let body = if let Some(file) =
                crate::catalog::local_body(state, old, Some(StorageKind::Files))?
            {
                file
            } else if let Some(file) = scanned_body(old)? {
                file
            } else if let Some(file) = catalog.matching_working_body(old)? {
                file
            } else {
                match Box::pin(folder.receiver.fetch_body(&mut catalog, peer, old)).await {
                    Ok((body, _)) => body.into_file(),
                    Err(e) if e.is::<MissingBody>() => continue,
                    Err(e) => return Err(e),
                }
            };
            if deleted && backup {
                backup_body(folder, &root, old, body.try_clone()?)?;
            }
            if history && crate::blocks::recover_plain(&mut db, old, body, true)? {
                layout::retire_cache(state, &db, old)?;
            }
        }
        Ok(())
    }

    pub fn backup(&self, folder: &FolderReplica, cat: &Catalog, root: &Dir) -> Result<()> {
        if !self.deleted.is_empty() {
            let blocks = cat.load_storage()?.options.block_store;
            for file in &self.deleted {
                backup_missing(folder, root, file, blocks)?;
            }
        }
        Ok(())
    }

    pub fn apply_local_removals(&self, cat: &mut Catalog, root: &Dir, state: &Path) -> Result<()> {
        if self.online.is_empty() {
            return Ok(());
        }
        let prior = self.baseline.as_ref().context("缺少目录基线")?;
        ensure!(
            object(root, "", true).as_ref() == Some(&prior.root),
            "工作目录已变化"
        );
        crate::blocks::online::prepare(state, cat, &self.online)?;
        cat.mark_missing_online(&self.online, |path| absent(root, path, prior))?;
        crate::blocks::online::recover(state, cat)
    }

    pub fn verify(&self, root: &Dir) -> Result<()> {
        let Some(prior) = &self.baseline else {
            return Ok(());
        };
        let mut aliases = BTreeSet::new();
        for (to, (id, directory)) in &self.checks {
            ensure!(
                object(root, to, *directory).as_ref() == Some(id),
                "移动目标已变化，请重新同步"
            );
            let from = &self.moves[to];
            if from.to_lowercase() == to.to_lowercase()
                && object(root, from, *directory).as_ref() == Some(id)
            {
                aliases.insert(from);
            }
        }
        for path in &self.removed {
            ensure!(
                aliases.contains(path) || absent(root, path, prior)?,
                "删除期间文件已重新出现，请重新同步"
            );
        }
        Ok(())
    }
}

fn backup_missing(
    folder: &FolderReplica,
    root: &Dir,
    file: &FileEntry,
    blocks: bool,
) -> Result<()> {
    let state = &folder.receiver.state;
    let Some(body) = crate::catalog::local_body(state, file, None)? else {
        return Ok(());
    };
    if blocks && state.join("cache").join(&file.hash).try_exists()? {
        return crate::snapshots::recycle_cached(state, file);
    }
    backup_body(folder, root, file, body)
}

fn backup_body(folder: &FolderReplica, root: &Dir, file: &FileEntry, mut body: File) -> Result<()> {
    let (mut tmp, slot) = temporary_slot(root, &folder.directory, "staging")?;
    use std::io::Seek;
    body.rewind()?;
    crate::blocks::copy_checked(body, tmp.as_file_mut(), &file.hash, file.size)?;
    tmp.as_file().sync_all()?;
    archive_copy(root, slot, Path::new(&file.path))
}

// Histories are local. Match only a single live descendant of an observed
// file, never two equal byte streams, and never merge two existing heads.
pub(super) fn follow_history(
    folder: &FolderReplica,
    cat: &Catalog,
    manifest: &BTreeMap<String, String>,
) -> Result<()> {
    let Some(prior) = baseline(cat)? else {
        return Ok(());
    };
    if !prior.paths.keys().any(|p| manifest.contains_key(p)) {
        return Ok(());
    }
    let view = cat.member_view()?;
    let mut live = BTreeMap::new();
    for edit in view.pending.values().filter(|c| c.file.is_some()) {
        live.entry(hex(edit.identity()))
            .and_modify(|p| *p = None)
            .or_insert(Some(&edit.path));
    }
    let mut moves = Vec::new();
    let storage = cat.load_storage()?;
    let root = Dir::open_ambient_dir(&folder.directory, ambient_authority())?;
    for (path, old) in &prior.paths {
        if let Some(id) = &old.family
            && manifest.contains_key(path)
            && view
                .pending
                .get(path)
                .is_some_and(|c| !c.directory && c.file.is_none())
            && let Some(Some(dest)) = live.get(id)
            && !manifest.contains_key(*dest)
        {
            // Archive before moving the version family away from the only
            // path that still contains these bytes.
            if storage.kind == Some(StorageKind::Files)
                && let Some(next) = view.pending[*dest].file.as_ref()
            {
                if manifest[path] != next.hash {
                    crate::blocks::preserve_before_replace(
                        &folder.receiver.state,
                        path,
                        Some(&next.hash),
                    )?;
                } else if root
                    .symlink_metadata(*dest)
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    && hash_file(&root, path)?.as_ref() == Some(&next.hash)
                {
                    // The peer publishing a rename may be online-only. Keep
                    // our only copy rather than deleting and downloading it.
                    crate::network::prepare_target(&root, Path::new(dest))?;
                    crate::rename::move_new(&root, &folder.directory, path, dest)?;
                    // Even online-only destinations must pass release_copy's
                    // remote verification before we can discard these bytes.
                    cat.mark_materialized(next)?;
                }
            }
            moves.push((path.as_str(), dest.as_str()));
        }
    }
    if !moves.is_empty() {
        crate::blocks::rename_many(&folder.receiver.state, moves)?;
    }
    Ok(())
}

/// A peer may miss the tombstone entirely. A new signed lineage at the
/// same path must retire the old head even when the body did not change.
pub(super) fn split_recreated(
    folder: &FolderReplica,
    cat: &Catalog,
    root: &Dir,
    entries: &[FileEntry],
) -> Result<()> {
    let Some(prior) = baseline(cat)? else {
        return Ok(());
    };
    let view = cat.member_view()?;
    let state = &folder.receiver.state;
    let mut limit = None;
    for entry in entries {
        let path = &entry.path;
        let Some(old) = prior.paths.get(path).and_then(|o| o.family.as_ref()) else {
            continue;
        };
        let Some(change) = view
            .pending
            .get(path)
            .filter(|c| c.file.as_ref().is_some_and(|f| f.hash == entry.hash))
        else {
            continue;
        };
        if *old == hex(change.identity()) {
            continue;
        }
        let keep = match limit {
            Some(n) => n,
            None => {
                let n = cat.storage_config()?.options.history_limit;
                limit = Some(n);
                n
            }
        };
        crate::blocks::forget(state, path, Some(keep))?;
        if hash_file(root, path)?.as_ref() == Some(&entry.hash) {
            crate::blocks::save_head(&mut crate::blocks::open(state)?, entry, None, keep)?;
        }
    }
    Ok(())
}
