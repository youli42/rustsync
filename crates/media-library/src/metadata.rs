use super::{Documents, Library, reading_id};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

const MEDIA_LIMIT: u64 = 256 * 1024;

fn validate_metadata(data: &Value) -> Result<()> {
    ensure!(
        data["schemaVersion"] == 1 && (data["id"].is_null() || data["id"].is_string()),
        "未知资料格式，保留原文件"
    );
    Ok(())
}

/// Validate the generated name and input limit before invoking an image decoder.
pub fn validate_cover(name: &str, size: usize) -> Result<()> {
    let suffix = name
        .strip_prefix("rs-cover-")
        .and_then(|s| s.strip_suffix(".jpg"))
        .context("封面文件名无效")?;
    ensure!(
        suffix.len() == 36
            && suffix.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
            && size <= 4 * 1024 * 1024,
        "封面无效或超过 4 MiB"
    );
    Ok(())
}

impl<D: Documents> Library<D> {
    fn read_media(&self, path: &str) -> Result<(Option<String>, Value)> {
        let name = path.rsplit('/').next().unwrap();
        ensure!(
            name == "media.json" || name.ends_with(".media.json"),
            "资料文件名无效"
        );
        let Some((tag, data)) =
            self.documents
                .read_validated_json(path, MEDIA_LIMIT, validate_metadata)?
        else {
            return Ok((None, Value::Null));
        };
        Ok((Some(tag), data))
    }

    /// Preserve ordering, duplicates and per-work errors in a bounded shelf request.
    pub fn media_records(&self, paths: &[String]) -> Result<Vec<Value>> {
        ensure!(paths.len() <= 16, "一次最多读取 16 份资料");
        Ok(paths
            .iter()
            .map(|path| {
                self.media_record(path, None, None)
                    .unwrap_or_else(|error| json!({"error":error.to_string()}))
            })
            .collect())
    }

    pub fn media_record(
        &self,
        path: &str,
        expected: Option<&str>,
        patch: Option<Value>,
    ) -> Result<Value> {
        let (version, mut data) = self.read_media(path)?;
        let Some(patch) = patch else {
            return Ok(json!({"data":data,"version":version}));
        };
        ensure!(
            version.as_deref() == expected,
            "版本冲突，已保留本机草稿与仓库版本"
        );
        if data.is_null() {
            let id = patch["id"].as_str().context("缺少 ID")?;
            ensure!(reading_id(id), "无效 ID");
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
                    v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
                    "无效列表"
                ),
                "coverHidden" => ensure!(v.is_boolean(), "无效封面选项"),
                "illustrations" => {
                    let map = v.as_object().context("无效插图映射")?;
                    for (chapter, paths) in map {
                        D::validate_path(chapter)?;
                        let items = paths.as_array().context("无效插图列表")?;
                        ensure!(items.len() <= 32, "每章最多 32 张插图");
                        for item in items {
                            D::validate_path(item.as_str().context("无效插图路径")?)?;
                        }
                    }
                }
                "cover" | "illustration" | "chapterFile" => {
                    let p = v.as_str().context("无效路径")?;
                    if !p.is_empty() {
                        D::validate_path(p)?;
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
    ) -> Result<Value> {
        ensure!(matches!(kind, "漫画" | "图片" | "小说"), "不支持的作品类型");
        ensure!(reading_id(new_id), "续读标识无效");
        let (version, mut data) = self.read_media(path)?;
        ensure!(
            version.as_deref() == expected,
            "作品资料已变化，请刷新后重试"
        );
        if data.is_null() {
            data = json!({"schemaVersion":1,"type":kind});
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
            let (_, witness) = self.read_media(other)?;
            ensure!(
                witness["id"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(old)),
                "作品资料已变化，请刷新后重试"
            );
        }
        data["id"] = json!(new_id);
        self.save_media(path, expected, data)
    }

    fn save_media(&self, path: &str, expected: Option<&str>, data: Value) -> Result<Value> {
        let bytes = serde_json::to_vec_pretty(&data)?;
        ensure!(bytes.len() as u64 <= MEDIA_LIMIT, "资料过大");
        let version = self.documents.put(path, expected, &bytes)?;
        Ok(json!({"data":data,"version":version}))
    }
}
