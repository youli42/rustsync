//! Compatibility support for repositories created before storage layouts were
//! recorded explicitly. New code should use `storage::backend` and should not
//! inspect the legacy cache directly.

use std::{collections::BTreeMap, fs::File, path::Path};

use anyhow::Result;
use cap_std::fs::Dir;
use rusqlite::OptionalExtension;

use super::{
    DEFAULT_HISTORY_LIMIT, StorageBackend, StorageKind, StorageLayout, StorageOptions, cache,
    verified_cached_body,
};
use crate::{
    blocks,
    catalog::{Catalog, FileEntry},
    folder::hash_file,
};
use tempfile::NamedTempFile;

struct LegacyBackend;

static LEGACY_BACKEND: LegacyBackend = LegacyBackend;

pub(crate) fn backend() -> &'static dyn StorageBackend {
    &LEGACY_BACKEND
}

impl StorageBackend for LegacyBackend {
    fn packed(&self) -> bool {
        false
    }

    fn open_body(&self, state: &Path, entry: &FileEntry) -> Result<Option<File>> {
        if let Some(file) = verified_cached_body(&state.join("cache").join(&entry.hash), entry)? {
            return Ok(Some(file));
        }
        Ok(blocks::cached(state, entry)?.map(NamedTempFile::into_file))
    }
}

// Untyped mirror stores and explicit stores may intentionally disable history.
// Only implicit ordinary-file stores get the default on upgrade or conversion.
pub(super) fn upgraded_options(layout: StorageLayout) -> StorageOptions {
    let mut options = layout.options;
    if layout.kind.is_none() && !options.block_store && options.history_limit == 0 {
        options.history_limit = DEFAULT_HISTORY_LIMIT;
    }
    options
}

pub(crate) fn enable_file_history(state: &Path) -> Result<()> {
    let mut catalog = Catalog::open(state)?;
    let saved = catalog.storage_config()?;
    if saved.kind.is_none() && !saved.options.block_store && saved.rebuilding.is_none() {
        let files = StorageLayout {
            kind: Some(StorageKind::Files),
            options: upgraded_options(saved),
            rebuilding: None,
        };
        catalog.replace_layout(saved, files)?;
    }
    Ok(())
}

// Also repairs interrupted acceptance of a local edit. Seed every plain head
// before retiring any shared content address.
pub(crate) fn seed_history(
    state: &Path,
    catalog: &Catalog,
    entries: &[FileEntry],
    root: &Dir,
    limit: u32,
) -> Result<()> {
    let resident = catalog.resident_files()?;
    let mut db = blocks::open(state)?;
    let heads = db
        .prepare("SELECT path, hash FROM versions WHERE current=1")?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let mut cached = Vec::new();
    for entry in entries {
        if resident.get(&entry.path) != Some(&entry.hash) {
            continue;
        }
        let current = heads.get(&entry.path) == Some(&entry.hash);
        let cache = state.join("cache").join(&entry.hash);
        let has_cache = cache.try_exists()?;
        if !current
            && (hash_file(root, &entry.path)?.as_ref() == Some(&entry.hash)
                || (has_cache && crate::catalog::body_is_valid(&cache, entry)?))
        {
            blocks::save_head(&mut db, entry, None, limit)?;
        }
        if has_cache {
            cached.push(entry);
        }
    }
    for entry in cached {
        if hash_file(root, &entry.path)?.as_ref() == Some(&entry.hash) {
            cache::retire_plain(state, &db, entry)?;
        }
    }
    Ok(())
}

// A retired unarchived plain version can still have a valid pre-layout
// cache body. Only ask a peer for a genuinely missing revision.
pub(crate) fn missing_history_body(state: &Path, id: i64) -> Result<Option<FileEntry>> {
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(None);
    }
    let Some(entry) = blocks::open(state)?
        .query_row(
            "SELECT path,hash,size FROM versions JOIN plain_versions ON version=id
             WHERE id=?1 AND current=0 AND name IS NULL",
            [id],
            |row| {
                Ok(FileEntry {
                    path: row.get(0)?,
                    hash: row.get(1)?,
                    size: row.get::<_, i64>(2)? as u64,
                    preview_hash: None,
                    times: None,
                    scan: None,
                })
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    entry.validate()?;
    let cached = state.join("cache").join(&entry.hash);
    Ok((!crate::catalog::body_is_valid(&cached, &entry)?).then_some(entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;

    #[test]
    fn upgrade_preserves_opt_in_mirrors_and_explicit_history_limits() {
        for (kind, block_store, limit) in [
            (None, true, 0),
            (None, false, 17),
            (Some(StorageKind::Files), false, 0),
            (Some(StorageKind::Blocks), true, 0),
        ] {
            let layout = StorageLayout {
                kind,
                rebuilding: None,
                options: StorageOptions {
                    block_store,
                    history_limit: limit,
                    history_days: 30,
                    ..Default::default()
                },
            };
            assert_eq!(upgraded_options(layout), layout.options);
        }
    }

    #[test]
    fn migration_only_marks_an_untyped_file_store() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join(".RustSync");
        std::fs::create_dir(&state)?;
        crate::catalog::Catalog::open(&state)?;

        enable_file_history(&state)?;

        let saved = Storage::load(&state)?;
        assert_eq!(saved.kind, Some(StorageKind::Files));
        assert_eq!(saved.options.history_limit, 5);
        Ok(())
    }

    #[test]
    fn migration_keeps_an_explicit_block_store_unchanged() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join(".RustSync");
        std::fs::create_dir(&state)?;
        let mut catalog = crate::catalog::Catalog::open(&state)?;
        catalog.update_storage(|storage| {
            storage.kind = Some(StorageKind::Blocks);
            storage.options.block_store = true;
            storage.options.history_limit = 9;
        })?;

        enable_file_history(&state)?;

        let saved = Storage::load(&state)?;
        assert_eq!(saved.kind, Some(StorageKind::Blocks));
        assert_eq!(saved.options.history_limit, 9);
        Ok(())
    }

    #[test]
    fn legacy_backend_prefers_a_verified_cache_body() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join(".RustSync");
        std::fs::create_dir(&state)?;
        let body = b"legacy body";
        let hash = blake3::hash(body).to_string();
        std::fs::create_dir(state.join("cache"))?;
        std::fs::write(state.join("cache").join(&hash), body)?;
        let entry = FileEntry {
            path: "legacy.txt".into(),
            size: body.len() as u64,
            hash,
            preview_hash: None,
            times: None,
            scan: None,
        };

        let mut file = backend().open_body(&state, &entry)?.expect("legacy body");
        let mut read = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut read)?;
        assert_eq!(read, body);
        Ok(())
    }
}
