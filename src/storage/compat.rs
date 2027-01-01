//! Compatibility support for repositories created before storage layouts were
//! recorded explicitly. New code should use `storage::backend` and should not
//! inspect the legacy cache directly.

use std::{fs::File, path::Path};

use anyhow::Result;

use super::{Storage, StorageBackend, StorageKind, verified_cached_body};
use crate::{blocks, catalog::FileEntry};
use tempfile::NamedTempFile;

pub(crate) struct LegacyBackend;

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

/// Upgrade the implicit ordinary-file layout used by older repositories.
///
/// This is deliberately a narrow migration. It only fills the missing layout
/// marker and default history limit, and never changes an explicit block store.
pub(crate) fn enable_file_history(state: &Path) -> Result<()> {
    let saved = Storage::load(state)?;
    if saved.kind.is_none() && !saved.options.block_store && saved.rebuilding.is_none() {
        Storage::update(state, |storage| {
            storage.kind = Some(StorageKind::Files);
            if storage.options.history_limit == 0 {
                storage.options.history_limit = 5;
            }
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
