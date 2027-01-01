//! Local repository renames are journaled across the filesystem move, signed
//! index commit, and the separate, idempotent block-history update.
use crate::{Receiver, catalog::Catalog};
use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, path::Path};

#[derive(Serialize, Deserialize)]
pub(crate) struct Pending {
    pub source: String,
    pub destination: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub projected: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    source_becomes_directory: bool,
    digest: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    more: Vec<Pending>,
}

impl Pending {
    // Explorer already moved the files. Insert only as published, in the
    // index transaction. Recovery must never try to undo a user's move.
    pub fn published_files(moves: impl Iterator<Item = (String, String)>) -> Option<Self> {
        let mut items = moves.map(|(source, destination)| Self {
            source,
            destination,
            projected: false,
            source_becomes_directory: false,
            digest: String::new(),
            more: Vec::new(),
        });
        let mut plan = items.next()?;
        plan.more = items.collect();
        Some(plan)
    }

    pub fn items(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(&self.more)
    }

    // A merge can reject an individual edit. Never commit a partial rename.
    pub fn verify_result(
        &self,
        entries: &[crate::catalog::FileEntry],
        trees: &BTreeMap<String, String>,
    ) -> Result<()> {
        let mut files = BTreeMap::new();
        let old = format!("{}/", self.source);
        let new = format!("{}/", self.destination);
        ensure!(
            trees.contains_key(&self.source) == self.source_becomes_directory,
            "源目录有并发更改"
        );
        for path in trees.keys().map(String::as_str) {
            ensure!(!path.starts_with(&old), "源目录有并发更改");
            if path == self.destination || path.starts_with(&new) {
                files.insert(
                    format!("{}/", &path[self.destination.len()..]),
                    String::new(),
                );
            }
        }
        for entry in entries {
            ensure!(
                entry.path != self.source && !entry.path.starts_with(&old),
                "源文件有并发更改，请同步后重试"
            );
            if entry.path == self.destination || entry.path.starts_with(&new) {
                files.insert(
                    entry.path[self.destination.len()..].to_owned(),
                    entry.hash.clone(),
                );
            }
        }
        ensure!(
            digest(&files)? == self.digest,
            "目标文件有并发更改，请同步后重试"
        );
        Ok(())
    }
}

fn validate(source: &str, destination: &str) -> Result<()> {
    crate::catalog::validate_path(source)?;
    crate::catalog::validate_path(destination)?;
    ensure!(
        source != destination
            && !destination.starts_with(&format!("{source}/"))
            && !source.starts_with(&format!("{destination}/")),
        "移动路径无效"
    );
    Ok(())
}

fn absent(root: &Dir, path: &str) -> Result<bool> {
    match root.symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}

#[cfg(windows)]
pub(crate) fn move_new_windows(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |path: &Path| {
        let mut name = path.as_os_str().encode_wide().collect::<Vec<_>>();
        if name.contains(&0) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        name.push(0);
        Ok(name)
    };
    let old = wide(source)?;
    let new = wide(destination)?;
    // SAFETY: both buffers are NUL-terminated and live through the call.
    if unsafe { windows_sys::Win32::Storage::FileSystem::MoveFileW(old.as_ptr(), new.as_ptr()) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// Keep both sides if another program creates the target after our checks.
// std::fs::rename may silently replace that file.
pub(crate) fn move_new(
    root: &Dir,
    directory: &Path,
    source: &str,
    destination: &str,
) -> Result<()> {
    validate(source, destination)?;
    ensure!(
        root.canonicalize(source)? == Path::new(source),
        "源路径已变更"
    );
    ensure!(absent(root, destination)?, "目标名称已存在");
    let open_parent = |name: &str| -> Result<Dir> {
        let parent = Path::new(name).parent().unwrap();
        if parent.as_os_str().is_empty() {
            return Ok(root.try_clone()?);
        }
        ensure!(root.canonicalize(parent)? == parent, "父目录已改变");
        Ok(root.open_dir(parent)?)
    };
    let parent = open_parent(source)?;
    let target = open_parent(destination)?;
    #[cfg(windows)]
    {
        move_new_windows(&directory.join(source), &directory.join(destination))?;
        // Keep the parent handle open until after MoveFileW.
        drop((parent, target));
    }
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        let _ = directory;
        let from = Path::new(source).file_name().unwrap();
        let to = Path::new(destination).file_name().unwrap();
        let result = rustix::fs::renameat_with(
            &parent,
            from,
            &target,
            to,
            rustix::fs::RenameFlags::NOREPLACE,
        );
        #[cfg(target_os = "android")]
        if matches!(
            result,
            Err(rustix::io::Errno::INVAL | rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS)
        ) {
            return copy_move_new(root, source, destination);
        }
        result?;
    }
    #[cfg(not(any(
        windows,
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple"
    )))]
    {
        let _ = (parent, target, directory);
        return Err(io::Error::new(io::ErrorKind::Unsupported, "此平台暂不支持安全改名").into());
    }
    Ok(())
}

// Some Android shared volumes reject RENAME_NOREPLACE. Never fall back to
// replacing rename. An interrupted copy must leave the original intact.
#[cfg(any(target_os = "android", test))]
fn copy_move_new(root: &Dir, source: &str, destination: &str) -> Result<()> {
    ensure!(
        root.symlink_metadata(source)?.is_file(),
        "当前存储不支持安全改名文件夹，请用系统文件管理器操作"
    );
    let before = tree_digest(root, source)?;
    let mut input = root.open(source)?;
    let mut output = root.open_with(
        destination,
        cap_std::fs::OpenOptions::new().write(true).create_new(true),
    )?;
    io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    drop((input, output));
    ensure!(
        tree_digest(root, destination)? == before && tree_digest(root, source)? == before,
        "改名期间文件已变化，已保留两份文件"
    );
    root.remove_file(source)?;
    Ok(())
}

#[test]
fn shared_volume_move_preserves_existing_files() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = Dir::open_ambient_dir(temp.path(), ambient_authority())?;
    root.write("old", b"original")?;
    root.write("new", b"other")?;
    assert!(copy_move_new(&root, "old", "new").is_err());
    assert_eq!(root.read("new")?, b"other");
    copy_move_new(&root, "old", "free")?;
    assert!(absent(&root, "old")?);
    assert_eq!(root.read("free")?, b"original");
    Ok(())
}

pub(crate) fn digest(files: &BTreeMap<String, String>) -> Result<String> {
    Ok(blake3::hash(&serde_json::to_vec(files)?)
        .to_hex()
        .to_string())
}

// The normal scanner can skip unreadable entries. Renames must fail closed:
// every local file, including untracked children, must match the signed index.
pub(crate) fn tree_digest(root: &Dir, base: &str) -> Result<String> {
    let mut pending = vec![base.to_owned()];
    let mut files = BTreeMap::new();
    while let Some(path) = pending.pop() {
        crate::catalog::validate_path(&path)?;
        ensure!(root.canonicalize(&path)? == Path::new(&path), "路径已改变");
        let meta = root.symlink_metadata(&path)?;
        if meta.is_dir() {
            files.insert(format!("{}/", &path[base.len()..]), String::new());
            for entry in root.read_dir(&path)? {
                let name = entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("子文件名无效"))?;
                pending.push(format!("{path}/{name}"));
            }
        } else {
            ensure!(meta.is_file(), "目录中包含非常规文件，无法安全改名");
            let hash = crate::folder::hash_file(root, &path)?.context("文件已变化，请先同步")?;
            files.insert(path[base.len()..].to_owned(), hash);
        }
    }
    digest(&files)
}

pub(crate) fn recover_if_needed(state: &Path, directory: &Path) -> Result<()> {
    if !state.join("index.sqlite3").try_exists()? {
        return Ok(());
    }
    let catalog = Catalog::open(state)?;
    if catalog.pending_rename()?.is_some() {
        let _guard = Catalog::try_lock_replication(state).context("正在处理改名，请稍后重试")?;
        recover(&catalog, state, directory)?;
    }
    Ok(())
}

pub(crate) fn recover(catalog: &Catalog, state: &Path, directory: &Path) -> Result<()> {
    let Some((plan, published)) = catalog.pending_rename()? else {
        return Ok(());
    };
    validate(&plan.source, &plan.destination)?;
    if published {
        for item in plan.items() {
            validate(&item.source, &item.destination)?;
        }
        crate::blocks::online::follow_moves(state, catalog)?;
        crate::blocks::rename_many(
            state,
            plan.items()
                .map(|i| (i.source.as_str(), i.destination.as_str())),
        )?;
    } else if catalog.load_storage()?.kind != Some(crate::StorageKind::Blocks) {
        let root = Dir::open_ambient_dir(directory, ambient_authority())?;
        // Before publication we can undo only a verified, unchanged move.
        // Never overwrite a newly created source or move a different target.
        if absent(&root, &plan.source)? && !absent(&root, &plan.destination)? {
            ensure!(
                tree_digest(&root, &plan.destination)? == plan.digest,
                "上次改名中断且内容已变化。请核对并手动将「{}」改回「{}」后重试",
                plan.destination,
                plan.source
            );
            move_new(&root, directory, &plan.destination, &plan.source)?;
        }
    }
    catalog.finish_rename()
}

pub(crate) fn execute(
    receiver: &Receiver,
    directory: &Path,
    source: &str,
    destination: &str,
) -> Result<()> {
    ensure!(
        Path::new(source).parent() == Path::new(destination).parent(),
        "请选择同一文件夹中的新名称"
    );
    execute_checked(receiver, directory, source, destination, None)
}

pub(crate) fn case_destination(source: &str) -> String {
    // Include the original spelling so concurrent renames of both variants
    // cannot choose the same name on a case-insensitive volume.
    let tag = blake3::hash(source.as_bytes()).to_hex();
    let (parent, name) = source.split_at(source.rfind('/').map_or(0, |i| i + 1));
    let (stem, ext) = name.split_at(name.rfind('.').filter(|&i| i != 0).unwrap_or(name.len()));
    format!("{parent}{stem} (冲突-{}){ext}", &tag[..12])
}

pub(crate) fn execute_checked(
    receiver: &Receiver,
    directory: &Path,
    source: &str,
    destination: &str,
    expected_hash: Option<&str>,
) -> Result<()> {
    execute_batch(receiver, directory, &[(source, destination, expected_hash)])
}

pub(crate) fn execute_batch(
    receiver: &Receiver,
    directory: &Path,
    moves: &[(&str, &str, Option<&str>)],
) -> Result<()> {
    let _guard = Catalog::lock_replication(&receiver.state)?;
    let _sync = Catalog::lock_sync(&receiver.state)?;
    execute_locked(receiver, directory, moves)
}

pub(crate) fn execute_locked(
    receiver: &Receiver,
    directory: &Path,
    moves: &[(&str, &str, Option<&str>)],
) -> Result<()> {
    execute_plan(receiver, directory, moves, false)
}

pub(crate) fn resolve_file_collision(
    receiver: &Receiver,
    directory: &Path,
    conflict: &crate::changes::FileCollision,
) -> Result<bool> {
    let state = &receiver.state;
    let _guard = Catalog::lock_replication(state)?;
    let _sync = Catalog::lock_sync(state)?;
    let catalog = Catalog::open(state)?;
    recover(&catalog, state, directory)?;
    let view = catalog.member_view()?;
    let source = &conflict.path;
    let Some(entry) = view
        .pending
        .get(source)
        .filter(|e| e.fingerprint() == conflict.revision)
        .and_then(|e| e.file.as_ref())
    else {
        return Ok(false);
    };
    // An index-only replica must not sign a rename on behalf of the holder.
    if !catalog.is_resident(entry)? {
        return Ok(false);
    }
    ensure!(
        catalog.load_storage()?.rebuilding.is_none(),
        "请先在设置中继续重建"
    );
    let root = Dir::open_ambient_dir(directory, ambient_authority())?;
    let used: std::collections::BTreeSet<_> = view
        .pending
        .values()
        .filter(|e| e.directory || e.file.is_some())
        .map(|e| e.path.to_lowercase())
        .chain(view.trees().into_keys().map(|p| p.to_lowercase()))
        .collect();
    let first = case_destination(source);
    for n in 1..=100 {
        let target = if n == 1 {
            first.clone()
        } else {
            format!("{first} ({n})")
        };
        if used.contains(&target.to_lowercase()) || !absent(&root, &target)? {
            continue;
        }
        execute_plan(
            receiver,
            directory,
            &[(source, &target, None)],
            source == &conflict.directory,
        )?;
        return Ok(true);
    }
    anyhow::bail!("无法为「{source}」分配可用的冲突副本名称")
}

fn execute_plan(
    receiver: &Receiver,
    directory: &Path,
    moves: &[(&str, &str, Option<&str>)],
    source_becomes_directory: bool,
) -> Result<()> {
    let mut endpoints = std::collections::BTreeSet::new();
    for &(from, to, _) in moves {
        validate(from, to)?;
        let pair = [from.to_lowercase(), to.to_lowercase()];
        for name in pair.iter().collect::<std::collections::BTreeSet<_>>() {
            ensure!(endpoints.insert(name.clone()), "批量移动的路径重复");
        }
    }
    for name in &endpoints {
        let prefix = format!("{name}/");
        ensure!(
            !endpoints
                .range(prefix.clone()..)
                .next()
                .is_some_and(|p| p.starts_with(&prefix)),
            "批量移动的源目录与目标目录重叠"
        );
    }
    let state = &receiver.state;
    let catalog = Catalog::open(state)?;
    recover(&catalog, state, directory)?;
    let (peer, replica) = catalog.replica_owner()?.context("没有可用的文件夹")?;
    ensure!(
        peer.is_repository() || catalog.member_view()?.offline,
        "同步状态已变化，请重试"
    );
    let root = Dir::open_ambient_dir(directory, ambient_authority())?;
    let files = catalog.replica_index(replica.ticket.share)?.1;
    let trees = catalog.member_view()?.trees();
    let mut edits = BTreeMap::new();
    let mut dirs = std::collections::BTreeSet::new();
    let mut plans = Vec::new();
    let saved = catalog.load_storage()?;
    let packed = saved.kind == Some(crate::StorageKind::Blocks);
    ensure!(packed || moves.len() == 1, "普通仓库只支持单次改名");
    let blocks = if packed && moves.iter().any(|m| m.2.is_some()) {
        Some(crate::blocks::open(state)?)
    } else {
        None
    };
    for &(source, destination, expected_hash) in moves {
        let src = format!("{source}/");
        let dst = format!("{destination}/");
        let target = destination.to_lowercase();
        let from = source.to_lowercase();
        ensure!(
            !target.starts_with(&format!("{from}/")) && !from.starts_with(&format!("{target}/")),
            "不能移动到自身或父目录"
        );
        let in_source = |p: &str| p == source || p.starts_with(&src);
        ensure!(
            !trees.keys().filter(|p| !in_source(p)).any(|p| {
                let dir = p.to_lowercase();
                dir == target || dir.starts_with(&format!("{target}/"))
            }),
            "目标目录已存在，禁止合并"
        );
        if let Some(hash) = expected_hash {
            ensure!(
                peer.is_repository()
                    && saved.kind == Some(crate::StorageKind::Blocks)
                    && saved.rebuilding.is_none(),
                "分块仓库尚未就绪"
            );
            ensure!(
                if hash.starts_with("dir:") {
                    trees.get(source).is_some_and(|v| v == hash)
                        && !files.iter().any(|f| f.path == source)
                        && !saved.view_deletes.keys().any(|p| in_source(p))
                } else {
                    files.iter().any(|f| f.path == source && f.hash == hash)
                        && !trees.contains_key(source)
                },
                "源文件已变更，保留挂载目录中的文件"
            );
            ensure!(
                !files.iter().filter(|f| !in_source(&f.path)).any(|f| {
                    let existing = f.path.to_lowercase();
                    existing == target
                        || existing.starts_with(&format!("{target}/"))
                        || target.starts_with(&format!("{existing}/"))
                }),
                "目标路径已被占用，已保留双方文件"
            );
        }
        ensure!(
            absent(&root, destination)?
                && !files
                    .iter()
                    .any(|f| f.path == destination || f.path.starts_with(&dst)),
            "目标名称已存在"
        );
        let mut expected = BTreeMap::new();
        for path in trees.keys().filter(|p| in_source(p)) {
            let suffix = &path[source.len()..];
            expected.insert(format!("{suffix}/"), String::new());
            edits.insert(path.clone(), None);
            dirs.insert(format!("{destination}{suffix}"));
        }
        for mut file in files
            .iter()
            .filter(|f| f.path == source || f.path.starts_with(&src))
            .cloned()
        {
            if let Some(db) = &blocks {
                // Verify in place; never assemble a second full file for a move.
                crate::blocks::verify_packed_head(db, &file)?;
            } else {
                ensure!(
                    crate::catalog::local_body(state, &file, saved.kind)?.is_some(),
                    "请先下载需要重命名的文件"
                );
            }
            let suffix = &file.path[source.len()..];
            expected.insert(suffix.to_owned(), file.hash.clone());
            edits.insert(file.path.clone(), None);
            file.path = format!("{destination}{suffix}");
            edits.insert(file.path.clone(), Some(file));
        }
        ensure!(!expected.is_empty(), "找不到源文件");
        if source_becomes_directory {
            // Publishing a tombstone here could beat a concurrent empty
            // directory. Publish its replacement and the moved file together.
            ensure!(
                expected.len() == 1 && expected.contains_key(""),
                "源文件已改变"
            );
            edits.remove(source);
            dirs.insert(source.to_owned());
        }
        plans.push(Pending {
            source: source.to_owned(),
            destination: destination.to_owned(),
            projected: expected_hash.is_some(),
            source_becomes_directory,
            digest: digest(&expected)?,
            more: Vec::new(),
        });
        if packed && !absent(&root, source)? {
            // Conversion can leave empty scaffolding behind, but never move
            // past a regular file or a redirected or untracked directory.
            let empty = expected
                .iter()
                .filter(|(name, _)| name.ends_with('/'))
                .map(|(p, h)| (p.clone(), h.clone()))
                .collect();
            ensure!(
                trees.contains_key(source) && tree_digest(&root, source)? == digest(&empty)?,
                "源路径存在尚未同步的内容"
            );
        }
    }
    let mut plan = plans.pop().context("缺少移动路径")?;
    plan.more = plans;
    if packed {
        catalog.begin_rename(&plan)?;
        let result = crate::folder::publish_tree_locked(receiver, edits, &dirs, Some(&plan));
        recover(&catalog, state, directory)?;
        result?;
        return Ok(());
    }
    let (source, destination, _) = moves[0];
    ensure!(
        tree_digest(&root, source).context("无法核对源文件，请确认文件已下载并完成同步")?
            == plan.digest,
        "存在未同步或未下载的文件，请同步后重试"
    );
    catalog.begin_rename(&plan)?;
    if let Err(error) = move_new(&root, directory, source, destination) {
        catalog.finish_rename()?;
        return Err(error);
    }
    let result = (|| -> Result<()> {
        ensure!(
            absent(&root, source)? && tree_digest(&root, destination)? == plan.digest,
            "移动期间文件已改变，未发布改名"
        );
        crate::folder::publish_tree_locked(receiver, edits, &dirs, Some(&plan))?;
        Ok(())
    })();
    recover(&catalog, state, directory).context("改名未完成，已保留恢复记录")?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FolderReplica, StorageOptions, blocks};
    use std::{fs, process::Command};

    #[tokio::test]
    async fn reopen_before_and_after_index_commit() -> Result<()> {
        const CHILD: &str = "RUSTSYNC_RENAME_CHILD_PHASE";
        const DIR: &str = "rename-child-share";
        if let Ok(phase) = std::env::var(CHILD) {
            let dir = std::env::current_dir()?.join(DIR);
            let receiver =
                Receiver::open(&std::env::current_dir()?.join("device"))?.in_folder(&dir)?;
            let catalog = Catalog::open(&receiver.state)?;
            let (_, replica) = catalog.replica_owner()?.unwrap();
            let mut entry = catalog.replica_index(replica.ticket.share)?.1.remove(0);
            let root = Dir::open_ambient_dir(&dir, ambient_authority())?;
            let plan = Pending {
                source: "old".into(),
                destination: "new".into(),
                digest: tree_digest(&root, "old")?,
                projected: false,
                source_becomes_directory: false,
                more: Vec::new(),
            };
            catalog.begin_rename(&plan)?;
            move_new(&root, &dir, "old", "new")?;
            if phase == "published" {
                entry.path = "new".into();
                crate::folder::publish_locked(
                    &receiver,
                    BTreeMap::from([("old".into(), None), ("new".into(), Some(entry))]),
                    Some(&plan),
                )?;
            }
            std::process::exit(93);
        }
        for phase in ["moved", "published"] {
            let tmp = tempfile::tempdir()?;
            let dir = tmp.path().join(DIR);
            fs::create_dir(&dir)?;
            let device = Receiver::open(&tmp.path().join("device"))?;
            let repo = FolderReplica::open(&device, &dir)?;
            repo.set_storage_options(StorageOptions {
                block_store: true,
                history_limit: 3,
                ..Default::default()
            })?;
            fs::write(dir.join("old"), b"first")?;
            let pairing = repo.create_repository().await?;
            fs::write(dir.join("old"), b"second")?;
            repo.sync(&pairing, true, true).await?;
            repo.pin_paths(vec!["old".into()])?;
            drop(repo);
            let child = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "rename::tests::reopen_before_and_after_index_commit",
                ])
                .env(CHILD, phase)
                .current_dir(tmp.path())
                .status()?;
            assert_eq!(child.code(), Some(93));
            assert!(dir.join("new").exists());
            let (live, other) = if phase == "published" {
                ("new", "old")
            } else {
                ("old", "new")
            };
            for _ in 0..2 {
                let reopened = FolderReplica::open(&device, &dir)?;
                let files = reopened.index()?.unwrap().files;
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].path, live);
                assert!(files[0].pinned);
                assert_eq!(fs::read(dir.join(live))?, b"second");
                assert!(!dir.join(other).exists());
                assert_eq!(
                    blocks::file_history_page(&dir, live, None)?.history_count,
                    1
                );
                assert!(
                    Catalog::open(&dir.join(".RustSync"))?
                        .pending_rename()?
                        .is_none()
                );
                reopened.sync(&pairing, true, true).await?;
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn locked_file_does_not_publish_or_leave_a_journal() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("repo");
        fs::create_dir(&dir)?;
        let device = Receiver::open(&temp.path().join("device"))?;
        let repo = FolderReplica::open(&device, &dir)?;
        let doc = dir.join("old");
        fs::write(&doc, b"kept")?;
        repo.create_repository().await?;
        let lock = fs::OpenOptions::new().read(true).share_mode(3).open(&doc)?;
        let error = repo.rename("old", "new").await.unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error),
            Some(32)
        );
        assert!(
            Catalog::open(&dir.join(".RustSync"))?
                .pending_rename()?
                .is_none()
        );
        assert_eq!(repo.index()?.unwrap().files[0].path, "old");
        assert_eq!(fs::read(&doc)?, b"kept");
        assert!(!dir.join("new").exists());
        drop(lock);
        repo.rename("old", "new").await?;
        assert_eq!(fs::read(dir.join("new"))?, b"kept");
        Ok(())
    }

    #[test]
    fn recovery_never_overwrites_new_content() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let state = crate::folder::metadata_directory(dir)?;
        let root = Dir::open_ambient_dir(dir, ambient_authority())?;
        let catalog = Catalog::open(&state)?;
        fs::write(dir.join("old"), "recorded")?;
        let plan = Pending {
            source: "old".into(),
            destination: "new".into(),
            digest: tree_digest(&root, "old")?,
            projected: false,
            source_becomes_directory: false,
            more: Vec::new(),
        };
        catalog.begin_rename(&plan)?;
        move_new(&root, dir, "old", "new")?;
        fs::write(dir.join("new"), "edited")?;
        assert!(recover_if_needed(&state, dir).is_err());
        assert!(catalog.pending_rename()?.is_some());
        assert!(!dir.join("old").exists());
        fs::write(dir.join("old"), "recreated")?;
        recover_if_needed(&state, dir)?;
        assert_eq!(fs::read(dir.join("old"))?, b"recreated");
        assert_eq!(fs::read(dir.join("new"))?, b"edited");
        assert!(catalog.pending_rename()?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn incomplete_tree_and_rejected_commit_do_not_publish_a_deletion() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("repo");
        fs::create_dir_all(dir.join("docs"))?;
        let device = Receiver::open(&temp.path().join("device"))?;
        let repo = FolderReplica::open(&device, &dir)?;
        let doc = dir.join("docs/one");
        fs::write(&doc, "saved")?;
        repo.create_repository().await?;
        let rename = || repo.rename("docs", "next");
        fs::write(dir.join("docs/extra"), "new")?;
        assert!(rename().await.is_err());
        fs::remove_file(dir.join("docs/extra"))?;
        fs::write(&doc, "unpublished")?;
        assert!(rename().await.is_err());
        assert_eq!(fs::read(&doc)?, b"unpublished");
        fs::write(&doc, "saved")?;
        fs::write(dir.join("next"), "taken")?;
        assert!(rename().await.is_err());
        assert_eq!(fs::read(dir.join("next"))?, b"taken");
        fs::remove_file(dir.join("next"))?;
        let db = rusqlite::Connection::open(dir.join(".RustSync/index.sqlite3"))?;
        db.execute_batch(
            "CREATE TRIGGER fail_rename BEFORE INSERT ON files WHEN NEW.path='next/one'
            BEGIN SELECT RAISE(ABORT,'test rollback'); END;",
        )?;
        assert!(format!("{:#}", rename().await.unwrap_err()).contains("test rollback"));
        assert_eq!(fs::read(&doc)?, b"saved");
        assert!(!dir.join("next").exists());
        assert_eq!(repo.index()?.unwrap().files[0].path, "docs/one");
        assert!(
            Catalog::open(&dir.join(".RustSync"))?
                .pending_rename()?
                .is_none()
        );
        db.execute_batch("DROP TRIGGER fail_rename")?;
        rename().await?;
        assert_eq!(fs::read(dir.join("next/one"))?, b"saved");
        Ok(())
    }
}
