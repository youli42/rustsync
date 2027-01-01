//! Library rules for shared work metadata and personal reading progress.
//! All reads are local. The host authorizes requests, supplies revision tokens
//! and is the only component allowed to fetch or publish resources.
use anyhow::Result;
use serde_json::Value;

mod metadata;
mod progress;

pub use metadata::validate_cover;
pub use progress::{PAGE_BYTES, POSITION_LIMIT, ReadingPosition, position_path};

/// A bounded view of one repository. A version identifies a revision, even
/// when its contents equal those of an earlier, deleted document.
pub trait Documents {
    /// Reject invalid paths, non-resident documents and oversized revisions.
    fn read(&self, path: &str, limit: u64) -> Result<Option<(String, Vec<u8>)>>;

    fn read_json(&self, path: &str, limit: u64) -> Result<Option<(String, Value)>> {
        self.read(path, limit)?
            .map(|(tag, bytes)| Ok((tag, serde_json::from_slice(&bytes)?)))
            .transpose()
    }

    /// Validate before caching a parse, and apply the caller's rules on hits too.
    fn read_validated_json(
        &self,
        path: &str,
        limit: u64,
        validate: fn(&Value) -> Result<()>,
    ) -> Result<Option<(String, Value)>> {
        let document = self.read_json(path, limit)?;
        if let Some((_, data)) = &document {
            validate(data)?;
        }
        Ok(document)
    }

    /// Recheck the version at commit time. None means create only.
    fn put(&self, path: &str, expected: Option<&str>, bytes: &[u8]) -> Result<String>;

    // References inside a document must follow the host's namespace rules.
    fn validate_path(path: &str) -> Result<()>;
    fn validate_hash(hash: &str) -> Result<()>;
}

pub struct Library<D> {
    documents: D,
}

impl<D: Documents> Library<D> {
    pub fn new(documents: D) -> Self {
        Self { documents }
    }
}

fn reading_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
