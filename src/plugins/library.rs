//! Local sidecar metadata and personal positions for the bundled library.
use crate::{FolderReplica, folder::resources::Mutation};
use anyhow::{Context, Result, ensure};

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

const MEDIA_LIMIT: u64 = 262144;

// Scoped to this replica. Never let a cache hit bypass residency or byte
// verification: an external editor can change a file before the next scan.
#[derive(Default)]
pub(crate) struct MediaCache {
    records: std::collections::BTreeMap<String, serde_json::Value>,
    bytes: usize,
}

impl FolderReplica {
    fn read_media(
        &self,
        cat: &crate::catalog::Catalog,
        path: &str,
    ) -> Result<(Option<String>, serde_json::Value)> {
        crate::catalog::validate_path(path)?;
        let name = path.rsplit('/').next().unwrap();
        ensure!(
            name == "media.json" || name.ends_with(".media.json"),
            "资料文件名无效"
        );
        let Some((tag, bytes)) = self.read_small_resource(cat, path, MEDIA_LIMIT)? else {
            return Ok((None, serde_json::Value::Null));
        };
        if let Some(data) = self.media_cache.lock().unwrap().records.get(&tag).cloned() {
            return Ok((Some(tag), data));
        }
        let data: serde_json::Value = serde_json::from_slice(&bytes)?;
        ensure!(
            data["schemaVersion"] == 1 && (data["id"].is_null() || data["id"].is_string()),
            "未知资料格式，保留原文件"
        );
        let mut cache = self.media_cache.lock().unwrap();
        if cache.records.len() >= 1024 || cache.bytes + bytes.len() > 2 * 1024 * 1024 {
            *cache = MediaCache::default();
        }
        cache.bytes += bytes.len();
        cache.records.insert(tag.clone(), data.clone());
        Ok((Some(tag), data))
    }

    /// One catalog per bounded shelf request. Preserve ordering, duplicates and
    /// per-book errors so a malformed sidecar cannot hide healthy neighbours.
    pub fn media_records(&self, paths: &[String]) -> Result<Vec<serde_json::Value>> {
        use serde_json::json;
        ensure!(paths.len() <= 16, "一次最多读取 16 份资料");
        let cat = self.resource_catalog()?;
        Ok(paths
            .iter()
            .map(|path| match self.read_media(&cat, path) {
                Ok((version, data)) => json!({"version":version,"data":data}),
                Err(e) => json!({"error":e.to_string()}),
            })
            .collect())
    }

    pub fn media_record(
        &self,
        path: &str,
        expected: Option<&str>,
        patch: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        use serde_json::json;
        let (version, mut data) = self.read_media(&self.resource_catalog()?, path)?;
        let tag = version.as_deref();
        let Some(patch) = patch else {
            return Ok(json!({"data":data,"version":tag}));
        };
        ensure!(tag == expected, "版本冲突，已保留本机草稿与仓库版本");
        if data.is_null() {
            let id = patch["id"].as_str().context("缺少 ID")?;
            ensure!(id.len() == 36, "无效 ID");
            data = json!({"schemaVersion":1,"id":id});
        }
        if data["id"].as_str().unwrap_or_default().is_empty() {
            ensure!(patch["id"].as_str().is_some_and(reading_id), "作品资料无效");
        } else {
            ensure!(data["id"] == patch["id"], "作品资料已变化，请刷新");
        }
        for (key, v) in patch.as_object().context("资料无效")? {
            match key.as_str() {
                "id" => {}
                "title" | "type" | "summary" => ensure!(v.is_string(), "无效文本"),
                "aliases" | "authors" | "tags" | "relatedIds" => ensure!(
                    v.as_array()
                        .is_some_and(|a| a.iter().all(serde_json::Value::is_string)),
                    "无效列表"
                ),
                "coverHidden" => ensure!(v.is_boolean(), "无效封面选项"),
                "illustrations" => {
                    let map = v.as_object().context("无效插图映射")?;
                    for (chapter, paths) in map {
                        crate::catalog::validate_path(chapter)?;
                        let items = paths.as_array().context("无效插图列表")?;
                        ensure!(items.len() <= 32, "每章最多 32 张插图");
                        for item in items {
                            crate::catalog::validate_path(item.as_str().context("无效插图路径")?)?;
                        }
                    }
                }
                "cover" | "illustration" | "chapterFile" => {
                    let p = v.as_str().context("无效路径")?;
                    if !p.is_empty() {
                        crate::catalog::validate_path(p)?;
                        ensure!(!p.contains([':', '\\']), "仅支持相对路径");
                    }
                }
                _ => anyhow::bail!("不支持的资料字段"),
            }
            if data[key] != *v {
                ensure!(
                    !data["lockedFields"]
                        .as_array()
                        .is_some_and(|fields| fields.iter().any(|f| f == key)),
                    "字段已锁定"
                );
                data[key] = v.clone();
            }
        }
        self.save_media(path, expected, data)
    }

    // Only this operation can re-key an existing work. A valid identity needs
    // evidence of a second record, even if the caller has a stale library index.
    pub fn prepare_reading(
        &self,
        path: &str,
        expected: Option<&str>,
        kind: &str,
        new_id: &str,
        duplicate: Option<&str>,
    ) -> Result<serde_json::Value> {
        use serde_json::json;
        ensure!(matches!(kind, "漫画" | "图片" | "小说"), "不支持的作品类型");
        ensure!(reading_id(new_id), "续读标识无效");
        let mut current = self.media_record(path, None, None)?;
        ensure!(
            current["version"].as_str() == expected,
            "作品资料已变化，请刷新后重试"
        );
        let data = &mut current["data"];
        if data.is_null() {
            *data = json!({"schemaVersion":1,"type":kind});
        }
        ensure!(
            !data["lockedFields"]
                .as_array()
                .is_some_and(|fields| fields.iter().any(|f| f == "id")),
            "作品资料已锁定"
        );
        if let Some(old) = data["id"].as_str().filter(|id| reading_id(id)) {
            let other = duplicate.context("作品已有续读资料，请刷新")?;
            ensure!(
                !path.eq_ignore_ascii_case(other) && !old.eq_ignore_ascii_case(new_id),
                "请刷新作品资料"
            );
            let witness = self.media_record(other, None, None)?;
            ensure!(
                witness["data"]["id"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(old)),
                "作品资料已变化，请刷新后重试"
            );
        }
        data["id"] = json!(new_id);
        self.save_media(path, expected, current["data"].take())
    }

    fn save_media(
        &self,
        path: &str,
        expected: Option<&str>,
        data: serde_json::Value,
    ) -> Result<serde_json::Value> {
        use serde_json::json;
        use std::io::{Seek, Write};
        let bytes = serde_json::to_vec_pretty(&data)?;
        ensure!(bytes.len() as u64 <= MEDIA_LIMIT, "资料过大");
        let mut file = self.resource_temp()?;
        file.write_all(&bytes)?;
        file.rewind()?;
        let version = self.resource_commit(path, expected, Mutation::Put(file))?;
        Ok(json!({"data":data,"version":version}))
    }
}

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

const POSITION_LIMIT: u64 = 16384;

fn position_path(work: &str, device: &str) -> Result<String> {
    ensure!(reading_id(work) && reading_id(device), "无效的续读标识");
    Ok(format!("rs-read-{work}-{device}.json"))
}

impl FolderReplica {
    /// Only for an authorized continuation read. Never change repository or pin policies.
    pub async fn ensure_reading_position(&self, work: &str, device: &str) -> Result<()> {
        self.ensure_small_resource(&position_path(work, device)?, POSITION_LIMIT)
            .await
    }

    pub fn reading_position(
        &self,
        work: &str,
        device: &str,
        expected: Option<&str>,
        update: Option<ReadingPosition>,
    ) -> Result<serde_json::Value> {
        use serde_json::json;
        use std::io::{Seek, Write};
        let path = position_path(work, device)?;
        let validate = |p: &ReadingPosition| -> Result<()> {
            ensure!(
                p.work == work && p.device == device && p.time < 9007199254740991,
                "续读标识不一致"
            );
            if let Some(offset) = p.offset {
                let start = u64::from(p.page) * 4096;
                ensure!(
                    offset >= start.saturating_sub(3) && offset < start + 4096,
                    "无效的正文位置"
                );
            }
            crate::catalog::validate_path(&p.chapter)?;
            crate::catalog::validate_hash(&p.hash)?;
            if let Some(name) = &p.member {
                crate::catalog::validate_path(name)?;
            }
            Ok(())
        };
        let current = self.read_small_resource(&self.resource_catalog()?, &path, POSITION_LIMIT)?;
        let tag = current.as_ref().map(|(version, _)| version.as_str());
        let current = if let Some((_, bytes)) = current.as_ref() {
            let saved: ReadingPosition = serde_json::from_slice(bytes)?;
            validate(&saved)?;
            Some(saved)
        } else {
            None
        };
        let Some(position) = update else {
            return Ok(json!({"version":tag,"data":current}));
        };
        ensure!(tag == expected, "进度已变化，请重新加载");
        validate(&position)?;
        let bytes = serde_json::to_vec(&position)?;
        ensure!(bytes.len() as u64 <= POSITION_LIMIT, "进度文件过大");
        let mut file = self.resource_temp()?;
        file.write_all(&bytes)?;
        file.rewind()?;
        let version = self.resource_commit(&path, expected, Mutation::Put(file))?;
        Ok(json!({"version":version,"data":position}))
    }
}
