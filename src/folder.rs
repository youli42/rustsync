use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use tempfile::NamedTempFile;

use crate::{
    FolderSyncReport, IndexSnapshot, Receiver, ReplicaRegistration,
    catalog::{Catalog, FileEntry},
};

const METADATA: &str = ".RustSync";

pub(crate) fn metadata_directory(directory: &Path) -> Result<PathBuf> {
    let directory = directory.canonicalize().context("resolve sync folder")?;
    let state = directory.join(METADATA);
    match fs::create_dir(&state) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("create folder metadata directory"),
    }
    let metadata = fs::symlink_metadata(&state)?;
    ensure!(
        metadata.is_dir() && !metadata.is_symlink() && state.canonicalize()? == state,
        "invalid folder metadata directory"
    );
    Ok(state)
}

pub struct FolderReplica {
    pub directory: PathBuf,
    receiver: Receiver,
}

impl FolderReplica {
    pub fn open(device: &Receiver, directory: &Path) -> Result<Self> {
        let directory = directory.canonicalize()?;
        let receiver = device.in_folder(&directory)?;
        Ok(Self {
            directory,
            receiver,
        })
    }

    pub fn index(&self) -> Result<Option<IndexSnapshot>> {
        let Some(mut index) = self.receiver.index()? else {
            return Ok(None);
        };
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        for entry in &mut index.files {
            entry.local = root
                .symlink_metadata(&entry.path)
                .is_ok_and(|meta| meta.is_file())
                && root
                    .canonicalize(&entry.path)
                    .is_ok_and(|relative| relative == Path::new(&entry.path));
        }
        Ok(Some(index))
    }

    pub fn backup_deleted(&self) -> Result<bool> {
        Catalog::open(&self.receiver.state)?.backup_deleted()
    }

    pub fn set_backup_deleted(&self, enabled: bool) -> Result<()> {
        Catalog::open(&self.receiver.state)?.set_backup_deleted(enabled)
    }

    pub fn serve(&self) -> ReplicaRegistration {
        self.receiver.serve_folder()
    }

    pub fn preview(&self, path: &str) -> Result<crate::Preview> {
        self.receiver.preview(path)
    }

    pub fn local_path(&self, path: &str) -> Result<PathBuf> {
        let (_, entry) = Catalog::open(&self.receiver.state)?.lookup(path)?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let relative = root.canonicalize(&entry.path)?;
        ensure!(
            relative == Path::new(&entry.path) && root.symlink_metadata(&relative)?.is_file(),
            "the local file is not available"
        );
        Ok(self.directory.join(relative))
    }

    async fn lock(&self) -> Result<File> {
        let state = self.receiver.state.clone();
        tokio::task::spawn_blocking(move || Catalog::lock_replication(&state)).await?
    }

    pub async fn release(&self, path: &str) -> Result<u64> {
        let _guard = self.lock().await?;
        let mut catalog = Catalog::open(&self.receiver.state)?;
        let (_, entry) = catalog.lookup(path)?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let file = hash_file(&root, path)?;
        ensure!(
            file.as_ref().is_none_or(|hash| hash == &entry.hash),
            "the local copy has changes that are not on the publisher"
        );
        if file.is_some() {
            root.remove_file(path)?;
        }
        let cached = catalog.release(path, &self.receiver.state)?;
        Ok(cached.saturating_add(file.map_or(0, |_| entry.size)))
    }

    pub async fn download(&self, path: &str) -> Result<u64> {
        let _guard = self.lock().await?;
        let catalog = Catalog::open(&self.receiver.state)?;
        let (cached, received) = self.receiver.get_with_stats(path).await?;
        let (_, entry) = catalog.lookup(path)?;
        ensure!(
            cached.file_name().and_then(|name| name.to_str()) == Some(entry.hash.as_str()),
            "file changed while downloading; rescan the folder"
        );
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let manifest = catalog.materialized_files()?;
        let previous = manifest.get(path);
        if hash_file(&root, path)?.as_ref() != Some(&entry.hash) {
            self.install_file(&root, path, &cached, previous)?;
        }
        catalog.mark_materialized(&entry)?;
        Ok(received)
    }

    fn install_file(
        &self,
        root: &Dir,
        path: &str,
        cached: &Path,
        previous: Option<&String>,
    ) -> Result<()> {
        let target = Path::new(path);
        if let Some(parent) = target.parent().filter(|path| !path.as_os_str().is_empty()) {
            ensure_parents(root, &self.directory, parent)?;
        }
        let (mut temp, slot) = temporary_slot(root, &self.directory, "staging")?;
        io::copy(&mut File::open(cached)?, temp.as_file_mut())?;
        temp.as_file_mut().sync_all()?;
        if let Ok(meta) = root.symlink_metadata(target)
            && (!meta.is_file() || hash_file(root, path)?.as_ref() != previous)
        {
            archive(root, &self.directory, path, "conflicts")?;
        }
        root.rename(slot, root, target)?;
        Ok(())
    }

    pub async fn sync(
        &self,
        pairing: &str,
        backup_deleted: bool,
        force: bool,
    ) -> Result<FolderSyncReport> {
        let _guard = self.lock().await?;
        let (peer, entries) = self.receiver.sync_connection(pairing, None, force).await?;
        let relative_paths: BTreeSet<_> = entries.iter().map(|entry| entry.path.as_str()).collect();
        let mut catalog = Catalog::open(&self.receiver.state)?;
        let manifest = catalog.materialized_files()?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        for (path, previous) in &manifest {
            if relative_paths.contains(path.as_str()) {
                continue;
            }
            let old = FileEntry {
                path: path.clone(),
                size: 0,
                hash: previous.clone(),
                preview_hash: None,
                mtime: None,
                created: None,
            };
            old.validate()?;
            if let Some(local) = hash_file(&root, path)? {
                if local != *previous {
                    archive(&root, &self.directory, path, "conflicts")?;
                } else if backup_deleted {
                    archive(&root, &self.directory, path, "deleted")?;
                } else {
                    root.remove_file(path)?;
                }
            }
            catalog.forget_materialized(path)?;
        }
        let mut downloaded_bytes = 0_u64;
        for entry in &entries {
            if !force && catalog.is_released(entry)? {
                continue;
            }
            let previous = manifest.get(&entry.path);
            if !force
                && previous == Some(&entry.hash)
                && root
                    .symlink_metadata(&entry.path)
                    .is_ok_and(|meta| meta.is_file())
            {
                continue;
            }
            let local = hash_file(&root, &entry.path)?;
            if local.as_ref() != Some(&entry.hash) {
                let (cached, received) = self.receiver.get_once(&mut catalog, peer, entry).await?;
                downloaded_bytes = downloaded_bytes.saturating_add(received);
                self.install_file(&root, &entry.path, &cached, previous)?;
            }
            if previous != Some(&entry.hash) {
                catalog.mark_materialized(entry)?;
            }
        }
        Ok(FolderSyncReport {
            files: entries.len(),
            downloaded_bytes,
        })
    }
}

fn hash_file(root: &Dir, path: &str) -> Result<Option<String>> {
    match root.symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    }
    if root.canonicalize(path)? != Path::new(path) {
        return Ok(None);
    }
    let mut hash = blake3::Hasher::new();
    io::copy(&mut root.open(path)?, &mut hash)?;
    Ok(Some(hash.finalize().to_hex().to_string()))
}

fn ensure_parents(root: &Dir, root_path: &Path, target: &Path) -> Result<()> {
    let mut path = PathBuf::new();
    for component in target.components() {
        path.push(component);
        match root.symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() && !meta.is_symlink() => {
                ensure!(
                    root.canonicalize(&path)? == path,
                    "invalid local parent directory"
                );
                continue;
            }
            Ok(_) => archive(
                root,
                root_path,
                path.to_str().context("invalid folder path")?,
                "conflicts",
            )?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        root.create_dir(&path)?;
    }
    Ok(())
}

fn temporary_slot(
    root: &Dir,
    root_path: &Path,
    category: &str,
) -> Result<(NamedTempFile, PathBuf)> {
    let directory = Path::new(METADATA).join(category);
    match root.create_dir(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    ensure!(
        root.canonicalize(&directory)? == directory,
        "invalid metadata subdirectory"
    );
    // A unique slot also preserves older backups with the same name.
    let temp = NamedTempFile::new_in(root_path.join(&directory))?;
    let slot = directory.join(temp.path().file_name().context("invalid temporary path")?);
    Ok((temp, slot))
}

fn archive(root: &Dir, root_path: &Path, path: &str, category: &str) -> Result<()> {
    let (temp, slot) = temporary_slot(root, root_path, category)?;
    let unique = slot.file_name().context("invalid backup path")?;
    let folder = Path::new(METADATA)
        .join(category)
        .join(format!("{}-backup", unique.to_string_lossy()));
    root.create_dir(&folder)?;
    let original = Path::new(path).file_name().context("invalid backup name")?;
    root.rename(path, root, folder.join(original))?;
    drop(temp);
    Ok(())
}
