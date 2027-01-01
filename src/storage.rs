use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Seek},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::catalog::{Catalog, FileEntry, validate_path};

pub(crate) mod cache;
pub(crate) mod compat;
pub(crate) mod rebuild;

pub(crate) const DEFAULT_HISTORY_LIMIT: u32 = 5;

/// The storage boundary used by readers that need a verified body.
///
/// A repository can keep its current body in the working tree, in the packed
/// block store, or in a legacy cache while it is being upgraded. Callers do
/// not need to know which layout is active, and the compatibility fallback is
/// kept behind this interface.
pub(crate) trait StorageBackend: Sync {
    fn packed(&self) -> bool;
    fn open_body(&self, state: &Path, entry: &FileEntry) -> Result<Option<File>>;
}

struct FilesBackend;
struct BlocksBackend;

static FILES_BACKEND: FilesBackend = FilesBackend;
static BLOCKS_BACKEND: BlocksBackend = BlocksBackend;

pub(crate) fn backend(kind: Option<StorageKind>) -> &'static dyn StorageBackend {
    match kind {
        Some(StorageKind::Blocks) => &BLOCKS_BACKEND,
        Some(StorageKind::Files) => &FILES_BACKEND,
        None => compat::backend(),
    }
}

pub(crate) fn is_packed(kind: Option<StorageKind>) -> bool {
    backend(kind).packed()
}

pub(crate) fn verified_cached_body(path: &Path, entry: &FileEntry) -> Result<Option<File>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("open cached file"),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != entry.size {
        return Ok(None);
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&mut file)?;
    if hasher.finalize().to_hex().as_str() != entry.hash {
        return Ok(None);
    }
    file.rewind()?;
    Ok(Some(file))
}

impl StorageBackend for FilesBackend {
    fn packed(&self) -> bool {
        false
    }

    fn open_body(&self, state: &Path, entry: &FileEntry) -> Result<Option<File>> {
        if let Some(file) =
            crate::catalog::working_body(state, &entry.path, &entry.hash, entry.size)?
        {
            return Ok(Some(file));
        }
        // Conversion may have already moved this head out of the working tree.
        compat::backend().open_body(state, entry)
    }
}

impl StorageBackend for BlocksBackend {
    fn packed(&self) -> bool {
        true
    }

    fn open_body(&self, state: &Path, entry: &FileEntry) -> Result<Option<File>> {
        Ok(crate::blocks::cached(state, entry)?.map(NamedTempFile::into_file))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Online,
    #[default]
    Offline,
    Pinned,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexQuality {
    Compact,
    #[default]
    Standard,
    High,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageOptions {
    pub block_store: bool,
    pub history_limit: u32,
    /// Maximum age since a version was superseded. Zero disables age expiry.
    pub history_days: u32,
    pub quality: IndexQuality,
    pub idle_days: u32,
    pub thumbnails: bool,
    pub metadata: bool,
    pub generate_for_peers: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageKind {
    Files,
    Blocks,
}

/// A single catalog snapshot. During conversion, `kind` and `options` still
/// describe the source until the last head and history entry are committed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StorageLayout {
    pub kind: Option<StorageKind>,
    pub rebuilding: Option<StorageKind>,
    pub options: StorageOptions,
}

impl StorageLayout {
    pub fn ready(&self, kind: StorageKind) -> bool {
        self.kind == Some(kind) && self.rebuilding.is_none()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Storage {
    pub kind: Option<StorageKind>,
    pub rebuilding: Option<StorageKind>,
    pub options: StorageOptions,
    // Explicit Explorer operations waiting for a decision or identity repair.
    pub view_dirs: BTreeMap<String, (String, String)>,
    pub managed_dirs: std::collections::BTreeSet<String>,
    pub view_deletes: BTreeMap<String, String>,
    pub view_moves: BTreeMap<String, (String, String)>,
    pub policies: BTreeMap<String, Availability>,
    pub accessed: BTreeMap<String, u64>,
}

impl Storage {
    pub fn layout(&self) -> StorageLayout {
        StorageLayout {
            kind: self.kind,
            rebuilding: self.rebuilding,
            options: self.options,
        }
    }

    pub fn load(state: &Path) -> Result<Self> {
        Catalog::open(state)?.load_storage()
    }

    pub fn update(state: &Path, update: impl FnOnce(&mut Self)) -> Result<()> {
        Catalog::open(state)?.update_storage(update)
    }

    pub fn policy(&self, mut path: &str) -> Option<Availability> {
        loop {
            if let Some(value) = self.policies.get(path) {
                return Some(*value);
            }
            if path.is_empty() {
                return None;
            }
            path = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }

    pub fn set_policy(&mut self, path: &str, policy: Availability) {
        let prefix = format!("{path}/");
        self.policies
            .retain(|key, _| !path.is_empty() && !key.starts_with(&prefix));
        self.policies.insert(path.to_owned(), policy);
        self.accessed.insert(path.to_owned(), now());
    }

    pub fn rename(&mut self, source: &str, destination: &str) {
        fn move_keys<T>(map: &mut BTreeMap<String, T>, source: &str, destination: &str) {
            let src = format!("{source}/");
            let dst = format!("{destination}/");
            map.retain(|k, _| k != destination && !k.starts_with(&dst));
            let keys: Vec<_> = map
                .keys()
                .filter(|k| k.as_str() == source || k.starts_with(&src))
                .cloned()
                .collect();
            for key in keys {
                if let Some(value) = map.remove(&key) {
                    map.insert(format!("{destination}{}", &key[source.len()..]), value);
                }
            }
        }
        move_keys(&mut self.policies, source, destination);
        move_keys(&mut self.accessed, source, destination);
    }

    pub fn should_release(&self, path: &str) -> bool {
        self.policy(path) == Some(Availability::Online)
            || self.expires(path).is_some_and(|deadline| deadline <= now())
    }

    pub fn expires(&self, path: &str) -> Option<u64> {
        let (parent, _) = path.rsplit_once('/').unwrap_or(("", ""));
        let first = self
            .accessed
            .get(path)
            .or_else(|| self.accessed.get(parent))
            .copied()?;
        (self.options.idle_days > 0 && self.policy(path) != Some(Availability::Pinned))
            .then(|| first.saturating_add(u64::from(self.options.idle_days) * 86_400_000))
    }

    pub fn touch(state: &Path, path: &str) -> Result<()> {
        Catalog::open(state)?.touch(path)
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis() as u64)
}

pub(crate) fn set_policy(state: &Path, path: &str, policy: Availability) -> Result<()> {
    if !path.is_empty() {
        validate_path(path)?;
    }
    Catalog::open(state)?.set_policy(path, policy)
}

pub(crate) fn set_options(state: &Path, options: StorageOptions) -> Result<()> {
    ensure!(options.history_limit <= 1000, "最多保留 1000 个历史版本");
    ensure!(options.history_days <= 3650, "历史保留期限最多为 3650 天");
    ensure!(
        options.idle_days <= 3650,
        "retention must be within 3650 days"
    );
    let mut catalog = Catalog::open(state)?;
    let layout = catalog.storage_config()?;
    ensure!(layout.rebuilding.is_none(), "正在重建存储");
    if let Some(kind) = layout.kind {
        ensure!(
            options.block_store == (kind == StorageKind::Blocks),
            "更改存储类型需要单独确认重建"
        );
    }
    let previous = layout.options;
    let next = StorageLayout { options, ..layout };
    catalog.replace_layout(layout, next)?;
    if (options.block_store || layout.kind.is_some())
        && (options.block_store != previous.block_store
            || previous.history_limit != options.history_limit
            || previous.history_days != options.history_days)
        && let Err(error) = crate::blocks::apply_retention(state, options)
    {
        catalog.replace_layout(next, layout)?;
        return Err(error);
    }
    if !options.metadata {
        catalog.clear_image_metadata()?;
    }
    let caches: &[&str] = if !options.thumbnails {
        &["offline-previews", "previews", "share-previews"]
    } else if previous.quality != options.quality {
        // Publisher-signed previews keep their original bytes.
        &["offline-previews"]
    } else {
        &[]
    };
    for name in caches {
        let directory = state.join(name);
        let Ok(files) = std::fs::read_dir(&directory) else {
            continue;
        };
        if directory.canonicalize().ok().as_deref() != Some(directory.as_path()) {
            continue;
        }
        for entry in files.filter_map(Result::ok) {
            let filename = entry.file_name();
            if entry.file_type().is_ok_and(|kind| kind.is_file())
                && filename
                    .to_str()
                    .and_then(|name| name.strip_suffix(".jpg"))
                    .is_some_and(|hash| crate::catalog::validate_hash(hash).is_ok())
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, body: &[u8]) -> FileEntry {
        FileEntry {
            path: path.into(),
            size: body.len() as u64,
            hash: blake3::hash(body).to_string(),
            preview_hash: None,
            times: None,
            scan: None,
        }
    }

    #[test]
    fn backend_selection_keeps_packed_and_compatibility_modes_distinct() {
        assert!(!is_packed(None));
        assert!(!is_packed(Some(StorageKind::Files)));
        assert!(is_packed(Some(StorageKind::Blocks)));
        assert!(!backend(None).packed());
        assert!(backend(Some(StorageKind::Blocks)).packed());
    }

    #[test]
    fn file_backend_reads_a_verified_working_copy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let directory = tmp.path().join("repo");
        let state = directory.join(".RustSync");
        std::fs::create_dir_all(&state)?;
        let body = b"working body";
        std::fs::write(directory.join("note.txt"), body)?;

        let mut file = backend(Some(StorageKind::Files))
            .open_body(&state, &entry("note.txt", body))?
            .expect("working body");
        let mut read = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut read)?;
        assert_eq!(read, body);
        Ok(())
    }

    #[test]
    fn file_backend_rejects_a_changed_working_copy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let directory = tmp.path().join("repo");
        let state = directory.join(".RustSync");
        std::fs::create_dir_all(&state)?;
        std::fs::write(directory.join("note.txt"), b"changed")?;

        assert!(
            backend(Some(StorageKind::Files))
                .open_body(&state, &entry("note.txt", b"original"))?
                .is_none()
        );
        Ok(())
    }
}
