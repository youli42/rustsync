use std::{
    collections::BTreeMap,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::catalog::{Catalog, validate_path};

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

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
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

#[derive(Default, Serialize, Deserialize)]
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
        Self::update(state, |storage| {
            storage.accessed.insert(path.to_owned(), now());
        })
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
    Storage::update(state, |storage| storage.set_policy(path, policy))
}

pub(crate) fn set_options(state: &Path, options: StorageOptions) -> Result<()> {
    ensure!(options.history_limit <= 1000, "最多保留 1000 个历史版本");
    ensure!(options.history_days <= 3650, "历史保留期限最多为 3650 天");
    ensure!(
        options.idle_days <= 3650,
        "retention must be within 3650 days"
    );
    let layout = Storage::load(state)?;
    ensure!(layout.rebuilding.is_none(), "正在重建存储");
    if let Some(kind) = layout.kind {
        ensure!(
            options.block_store == (kind == StorageKind::Blocks),
            "更改存储类型需要单独确认重建"
        );
    }
    let previous = layout.options;
    Storage::update(state, |storage| storage.options = options)?;
    if (options.block_store || layout.kind.is_some())
        && (options.block_store != previous.block_store
            || previous.history_limit != options.history_limit
            || previous.history_days != options.history_days)
        && let Err(error) = crate::blocks::apply_retention(state, options)
    {
        Storage::update(state, |storage| storage.options = previous)?;
        return Err(error);
    }
    if !options.metadata {
        Catalog::open(state)?.clear_image_metadata()?;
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
