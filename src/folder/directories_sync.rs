//! Directories are signed RS3 entries. A missing directory on disk alone
//! never authorizes a tombstone, even after an incomplete scan.
use super::*;
use crate::changes::View;

type Projected = BTreeMap<String, (String, String)>;

pub(super) fn check_file_path(view: &View, path: &str) -> Result<()> {
    let name = path.to_lowercase();
    for edit in view
        .pending
        .values()
        .filter(|e| e.directory || e.file.is_some())
    {
        let old = edit.path.to_lowercase();
        ensure!(
            edit.path == path && !edit.directory
                || (old != name
                    && !old.starts_with(&format!("{name}/"))
                    && (edit.directory || !name.starts_with(&format!("{old}/")))),
            "文件与已有路径冲突，已保留双方内容"
        );
    }
    Ok(())
}

fn additions(view: &View, dirs: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let mut used = BTreeMap::new();
    for edit in view
        .pending
        .values()
        .filter(|e| e.directory || e.file.is_some())
    {
        used.insert(
            edit.path.to_lowercase(),
            (edit.path.as_str(), edit.directory),
        );
    }
    let mut new = BTreeSet::new();
    for path in dirs {
        crate::catalog::validate_path(path)?;
        let mut part = path.as_str();
        loop {
            if let Some((name, directory)) = used.insert(part.to_lowercase(), (part, true)) {
                ensure!(
                    directory && name == part,
                    "「{part}」已被占用，未合并文件夹"
                );
            } else {
                new.insert(part.to_owned());
            }
            let Some((parent, _)) = part.rsplit_once('/') else {
                break;
            };
            part = parent;
        }
    }
    Ok(new)
}

pub(super) fn ensure_directory(root: &Dir, path: &str) -> Result<()> {
    crate::catalog::validate_path(path)?;
    if !root.try_exists(path)? {
        root.create_dir(path)?;
    }
    ensure!(
        root.symlink_metadata(path)?.is_dir() && root.canonicalize(path)? == Path::new(path),
        "「{path}」与本地路径冲突，已保留本地内容"
    );
    Ok(())
}

impl FolderReplica {
    pub fn projected_directories(&self) -> Result<Projected> {
        Ok(Storage::load(&self.receiver.state)?.view_dirs)
    }

    pub fn remember_directories(&self, dirs: Projected) -> Result<()> {
        if dirs != self.projected_directories()? {
            Storage::update(&self.receiver.state, |s| s.view_dirs = dirs)?;
        }
        Ok(())
    }

    pub fn create_view_directories(&self, dirs: &BTreeSet<String>) -> Result<()> {
        let state = &self.receiver.state;
        let _guard = Catalog::lock_replication(state)?;
        let _sync = Catalog::lock_sync(state)?;
        let cat = Catalog::open(state)?;
        view::packed(&cat)?;
        let changes = cat.member_view()?;
        let new = additions(&changes, dirs)?;
        if !new.is_empty() {
            publish_tree_locked(&self.receiver, BTreeMap::new(), &new, None)?;
        }
        Ok(())
    }

    pub async fn move_view_directory(
        &self,
        source: &str,
        target: &str,
        version: &str,
    ) -> Result<()> {
        self.move_view_directories(&[(source, target, version)])
            .await
    }

    pub async fn move_view_directories(&self, moves: &[(&str, &str, &str)]) -> Result<()> {
        let index = self.cloud_index()?.context("没有可用的索引")?;
        let mut checked = Vec::new();
        for &(source, target, version) in moves {
            crate::catalog::validate_path(source)?;
            crate::catalog::validate_path(target)?;
            ensure!(
                index
                    .directory_versions
                    .get(source)
                    .is_some_and(|v| v == version),
                "「{source}」的内容已变化，未移动，请检查双方内容"
            );
            checked.push((source, target, Some(version)));
        }
        // cloud_index is path-sorted. Only fetch missing bodies. Under
        // the commit locks execute_batch verifies all packed heads again.
        for &(source, _, _) in moves {
            let prefix = format!("{source}/");
            let start = index.files.partition_point(|file| file.path < prefix);
            for file in index.files[start..]
                .iter()
                .take_while(|f| f.path.starts_with(&prefix))
                .filter(|f| !f.local)
            {
                self.ensure_view_copy(&file.path, &file.content_hash)
                    .await?;
            }
        }
        crate::rename::execute_batch(&self.receiver, &self.directory, &checked)
    }
}

// Import empty folders on first scan and in recovered snapshots. Stale
// scaffolding left by conversion must not revive a signed deletion.
pub(super) fn new_directories(
    cat: &Catalog,
    changes: &View,
    dirs: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let managed = cat.load_storage()?.managed_dirs;
    let candidates: BTreeSet<_> = dirs
        .iter()
        .filter(|path| {
            !managed.contains(*path)
                && !changes
                    .pending
                    .get(*path)
                    .is_some_and(|c| c.directory || c.file.is_some())
        })
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Ok(Default::default());
    }
    additions(changes, &candidates)
}

impl FolderReplica {
    pub(super) fn install_directories(
        &self,
        cat: &mut Catalog,
        root: &Dir,
        discover: bool,
    ) -> Result<()> {
        let saved = cat.load_storage()?;
        let trees = cat.member_view()?.trees();
        let live = trees.into_keys().collect::<BTreeSet<_>>();
        for path in saved
            .managed_dirs
            .difference(&live)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            crate::catalog::validate_path(path)?;
            if root.canonicalize(path).is_ok_and(|p| p == Path::new(path)) {
                // Never recurse into untracked data.
                let _ = root.remove_dir(path);
            }
        }
        if saved.kind != Some(StorageKind::Blocks) {
            for path in &live {
                if discover || !saved.managed_dirs.contains(path) {
                    ensure_directory(root, path)?;
                }
            }
        }
        if saved.managed_dirs != live {
            cat.update_storage(|s| s.managed_dirs = live)?;
        }
        Ok(())
    }
}
