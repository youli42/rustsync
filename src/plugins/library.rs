//! Bind the bundled library to signed repository documents. Only the explicit
//! continuation command can download. Shelf reads always stay local.
use crate::{FolderReplica, catalog, folder::resources::ResourceDocuments};
use anyhow::Result;
use rustsync_media_library::{Documents, Library, POSITION_LIMIT, position_path};
pub use rustsync_media_library::{PAGE_BYTES, ReadingPosition, validate_cover};
use serde_json::Value;

impl Documents for ResourceDocuments<'_> {
    fn read(&self, path: &str, limit: u64) -> Result<Option<(String, Vec<u8>)>> {
        ResourceDocuments::read(self, path, limit)
    }

    fn read_validated_json(
        &self,
        path: &str,
        limit: u64,
        validate: fn(&Value) -> Result<()>,
    ) -> Result<Option<(String, Value)>> {
        self.read_cached_json(path, limit, validate)
    }

    fn put(&self, path: &str, expected: Option<&str>, bytes: &[u8]) -> Result<String> {
        self.put_bytes(path, expected, bytes)
    }

    fn validate_path(path: &str) -> Result<()> {
        catalog::validate_path(path)
    }

    fn validate_hash(hash: &str) -> Result<()> {
        catalog::validate_hash(hash)
    }
}

impl FolderReplica {
    fn library(&self) -> Result<Library<ResourceDocuments<'_>>> {
        Ok(Library::new(self.resource_documents()?))
    }

    pub fn media_records(&self, paths: &[String]) -> Result<Vec<Value>> {
        self.library()?.media_records(paths)
    }

    pub fn media_record(
        &self,
        path: &str,
        expected: Option<&str>,
        patch: Option<Value>,
    ) -> Result<Value> {
        self.library()?.media_record(path, expected, patch)
    }

    pub fn prepare_reading(
        &self,
        path: &str,
        expected: Option<&str>,
        kind: &str,
        new_id: &str,
        duplicate: Option<&str>,
    ) -> Result<Value> {
        self.library()?
            .prepare_reading(path, expected, kind, new_id, duplicate)
    }

    pub async fn ensure_reading_position(&self, work: &str, device: &str) -> Result<()> {
        let path = position_path(work, device)?;
        self.resource_documents()?
            .ensure_local(&path, POSITION_LIMIT)
            .await
    }

    pub fn reading_position(
        &self,
        work: &str,
        device: &str,
        expected: Option<&str>,
        update: Option<ReadingPosition>,
    ) -> Result<Value> {
        self.library()?
            .reading_position(work, device, expected, update)
    }
}
