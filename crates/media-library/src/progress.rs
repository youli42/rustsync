use super::{Documents, Library, reading_id};
use anyhow::{Result, ensure};

/// Personal reading positions live in a separately selected repository, never in media.json.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ReadingPosition {
    pub work: String,
    pub device: String,
    pub chapter: String,
    pub hash: String,
    pub page: u32,
    pub scroll: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    pub member: Option<String>,
    pub time: u64,
}

pub const POSITION_LIMIT: u64 = 16 * 1024;
pub const PAGE_BYTES: u64 = 4096;

pub fn position_path(work: &str, device: &str) -> Result<String> {
    ensure!(reading_id(work) && reading_id(device), "无效的续读标识");
    Ok(format!("rs-read-{work}-{device}.json"))
}

impl ReadingPosition {
    /// The full path is local to the source repository. Only the work-relative
    /// chapter belongs in the progress document.
    pub fn matches_source(&self, path: &str) -> bool {
        path.strip_suffix(&self.chapter)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
    }

    fn validate<D: Documents>(&self, work: &str, device: &str) -> Result<()> {
        ensure!(
            self.work == work && self.device == device && self.time < 9007199254740991,
            "续读标识不一致"
        );
        if let Some(offset) = self.offset {
            let start = u64::from(self.page) * PAGE_BYTES;
            ensure!(
                offset >= start.saturating_sub(3) && offset < start + PAGE_BYTES,
                "无效的正文位置"
            );
        }
        D::validate_path(&self.chapter)?;
        D::validate_hash(&self.hash)?;
        if let Some(name) = &self.member {
            D::validate_path(name)?;
        }
        Ok(())
    }
}

impl<D: Documents> Library<D> {
    pub fn reading_position(
        &self,
        work: &str,
        device: &str,
        expected: Option<&str>,
        update: Option<ReadingPosition>,
    ) -> Result<serde_json::Value> {
        use serde_json::json;
        let path = position_path(work, device)?;
        let current = self.documents.read(&path, POSITION_LIMIT)?;
        let tag = current.as_ref().map(|(version, _)| version.as_str());
        let current = if let Some((_, bytes)) = current.as_ref() {
            let saved: ReadingPosition = serde_json::from_slice(bytes)?;
            saved.validate::<D>(work, device)?;
            Some(saved)
        } else {
            None
        };
        let Some(position) = update else {
            return Ok(json!({"version":tag,"data":current}));
        };
        ensure!(tag == expected, "进度已变化，请重新加载");
        position.validate::<D>(work, device)?;
        let bytes = serde_json::to_vec(&position)?;
        ensure!(bytes.len() as u64 <= POSITION_LIMIT, "进度文件过大");
        let version = self.documents.put(&path, expected, &bytes)?;
        Ok(json!({"version":version,"data":position}))
    }
}
