//! Native commands of the bundled library page.
use super::*;

fn authorize(desktop: &Desktop, id: &str) -> Result<(), String> {
    let prefs = desktop.preferences.lock().map_err(message)?;
    if !prefs.plugins.effective("org.rustsync.library", id) {
        return Err("此仓库未启用媒体库".into());
    }
    Ok(())
}

#[cfg(desktop)]
pub(super) mod reader;

#[cfg(desktop)]
fn bundled_reader(
    registry: &rustsync::plugins::Registry,
    repo: &str,
) -> Result<serde_json::Value, String> {
    const ID: &str = "example.ink-reader";
    if registry.installed.contains_key(ID) {
        return Err("仅支持内置阅读器".into());
    }
    let reader = registry.manifest(ID).ok_or("缺少内置阅读器")?;
    let settings = registry
        .resolve(ID, repo, &reader.version)
        .map_err(message)?;
    let configured: std::collections::BTreeSet<_> = registry
        .defaults
        .get(ID)
        .into_iter()
        .chain(
            registry
                .overrides
                .get(repo)
                .and_then(|r| r.get(ID))
                .map(|v| &v.values),
        )
        .flat_map(|values| values.keys())
        .collect();
    let mut data = serde_json::to_value(reader).map_err(message)?;
    data["settings"] = settings;
    data["configured"] = serde_json::json!(configured);
    Ok(data)
}

#[tauri::command]
pub(super) async fn comic_info(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
) -> Result<String, String> {
    authorize(&desktop, &id)?;
    let repo = desktop.repository(&id).await?;
    let permit = rustsync::plugin_io::DECODERS
        .acquire()
        .await
        .map_err(message)?;
    async_runtime::spawn_blocking(move || {
        let _permit = permit;
        rustsync::plugin_io::comic_info(repo.folder.open_download(&path).map_err(message)?, &path)
            .map_err(message)
    })
    .await
    .map_err(message)?
}

fn check_pair(
    registry: &rustsync::plugins::Registry,
    source: &str,
    target: &str,
) -> Result<(), String> {
    if source == target
        || ![source, target]
            .iter()
            .all(|id| registry.effective("org.rustsync.library", id))
    {
        return Err("作品和个人仓库必须不同且均已启用媒体库".into());
    }
    Ok(())
}

// The full repository-relative path is local IPC metadata only. A position
// sent to another device contains just the chapter relative to the work.
fn check_source(
    folder: &FolderReplica,
    path: Option<&str>,
    position: &rustsync::ReadingPosition,
) -> Result<(), String> {
    let path = path.ok_or("缺少续读来源")?;
    if !path
        .strip_suffix(&position.chapter)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
    {
        return Err("续读章节与来源不匹配".into());
    }
    folder
        .verify_indexed_files([(path, position.hash.as_str())])
        .map_err(|_| "作品已变化或不可用，请刷新媒体库后再发送进度".to_owned())
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub(super) async fn reading_position(
    desktop: State<'_, Desktop>,
    id: String,
    source_id: String,
    source_path: Option<String>,
    work: String,
    device: String,
    expected: Option<String>,
    update: Option<rustsync::ReadingPosition>,
) -> Result<serde_json::Value, String> {
    // Keep writes serialized with permission changes and stop_share through
    // commit. Reads can do disk I/O unlocked, then discard a stale result.
    let writing = update.is_some();
    let _guard = if writing {
        Some(desktop.folder_changes.lock().await)
    } else {
        None
    };
    let source = desktop.repository(&source_id).await?;
    let target = desktop.repository(&id).await?;
    let authorize_pair = || {
        check_pair(
            &desktop.preferences.lock().map_err(message)?.plugins,
            &source_id,
            &id,
        )
    };
    authorize_pair()?;
    if writing {
        target.require_running()?;
    } else if !target.paused() {
        // Pausing stops network transfers but keeps offline positions readable.
        Box::pin(target.folder.ensure_reading_position(&work, &device))
            .await
            .map_err(message)?;
    }
    let repo = target.clone();
    let origin = source.clone();
    let result = async_runtime::spawn_blocking(move || {
        if let Some(position) = &update {
            check_source(&origin.folder, source_path.as_deref(), position)?;
        }
        repo.folder
            .reading_position(&work, &device, expected.as_deref(), update)
            .map_err(message)
    })
    .await
    .map_err(message)??;
    if !writing {
        if !Arc::ptr_eq(&source, &desktop.repository(&source_id).await?)
            || !Arc::ptr_eq(&target, &desktop.repository(&id).await?)
        {
            return Err("续读仓库已变化".into());
        }
        authorize_pair()?;
    }
    Ok(result)
}

#[tauri::command]
pub(super) async fn import_cover(
    desktop: State<'_, Desktop>,
    id: String,
    directory: String,
    name: String,
    bytes: Vec<u8>,
) -> Result<(), String> {
    authorize(&desktop, &id)?;
    let repo = desktop.repository(&id).await?;
    repo.require_running()?;
    let suffix = name
        .strip_prefix("rs-cover-")
        .and_then(|s| s.strip_suffix(".jpg"))
        .ok_or("封面文件名无效")?;
    if suffix.len() != 36
        || !suffix.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
        || bytes.len() > 4194304
    {
        return Err("封面无效或超过 4 MiB".into());
    }
    let permit = rustsync::plugin_io::DECODERS
        .acquire()
        .await
        .map_err(message)?;
    async_runtime::spawn_blocking(move || {
        use std::io::{Seek, Write};
        let _permit = permit;
        let jpeg = rustsync::normalize_cover(&bytes).ok_or("无法解码封面")?;
        let mut tmp = tempfile::tempfile().map_err(message)?;
        tmp.write_all(&jpeg).map_err(message)?;
        tmp.rewind().map_err(message)?;
        repo.folder
            .import_file(&directory, &name, tmp)
            .map_err(message)
    })
    .await
    .map_err(message)?
}

#[tauri::command]
pub(super) async fn prepare_reading(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    expected: Option<String>,
    kind: String,
    new_id: String,
    duplicate: Option<String>,
) -> Result<serde_json::Value, String> {
    authorize(&desktop, &id)?;
    let repo = desktop.repository(&id).await?;
    repo.require_running()?;
    async_runtime::spawn_blocking(move || {
        repo.folder
            .prepare_reading(
                &path,
                expected.as_deref(),
                &kind,
                &new_id,
                duplicate.as_deref(),
            )
            .map_err(message)
    })
    .await
    .map_err(message)?
}

#[tauri::command]
pub(super) async fn media_records(
    desktop: State<'_, Desktop>,
    id: String,
    paths: Vec<String>,
) -> Result<Vec<serde_json::Value>, String> {
    authorize(&desktop, &id)?;
    let repo = desktop.repository(&id).await?;
    let current = repo.clone();
    let records = async_runtime::spawn_blocking(move || {
        current.folder.media_records(&paths).map_err(message)
    })
    .await
    .map_err(message)??;
    if !Arc::ptr_eq(&repo, &desktop.repository(&id).await?) {
        return Err("作品仓库已变化".into());
    }
    authorize(&desktop, &id)?;
    Ok(records)
}

#[tauri::command]
pub(super) async fn media_record(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    expected: Option<String>,
    patch: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    authorize(&desktop, &id)?;
    let repo = desktop.repository(&id).await?;
    if patch.is_some() {
        repo.require_running()?;
    }
    async_runtime::spawn_blocking(move || {
        repo.folder
            .media_record(&path, expected.as_deref(), patch)
            .map_err(message)
    })
    .await
    .map_err(message)?
}

#[tauri::command]
pub(super) async fn reading_page(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    page: u32,
) -> Result<preview::Text, String> {
    if !matches!(
        path.rsplit_once('.')
            .map(|(_, s)| s.to_ascii_lowercase())
            .as_deref(),
        Some("txt" | "md")
    ) {
        return Err("仅支持 TXT 和 Markdown".into());
    }
    authorize(&desktop, &id)?;
    let repo = desktop.repository(&id).await?;
    async_runtime::spawn_blocking(move || {
        preview::reading_page(repo.folder.open_download(&path).map_err(message)?, page)
    })
    .await
    .map_err(message)?
}

#[cfg(test)]
mod tests {
    use super::check_pair;
    use rustsync::plugins::{Registry, Request};

    #[cfg(desktop)]
    #[test]
    fn only_enabled_bundled_code_can_run_in_reader_window() {
        let mut plugins = Registry::default();
        let id = "example.ink-reader";
        assert!(super::bundled_reader(&plugins, "A").is_err());
        plugins
            .apply(
                Request::Set {
                    plugin: id.into(),
                    repo: Some("A".into()),
                    enabled: Some(true),
                    values: None,
                },
                &[],
            )
            .unwrap();
        let reader = super::bundled_reader(&plugins, "A").unwrap();
        assert_eq!(reader["id"], id);
        assert!(reader["javascript"].is_string());
        assert!(super::bundled_reader(&plugins, "B").is_err());
        plugins
            .installed
            .insert(id.into(), plugins.manifest(id).unwrap().clone());
        assert!(super::bundled_reader(&plugins, "A").is_err());
    }

    #[test]
    fn progress_requires_both_repositories() {
        let mut plugins = Registry::default();
        let set = |repo: &str, enabled| Request::Set {
            plugin: "org.rustsync.library".into(),
            repo: Some(repo.into()),
            enabled: Some(enabled),
            values: None,
        };
        plugins.apply(set("B", true), &[]).unwrap();
        assert!(check_pair(&plugins, "A", "B").is_err());
        plugins.apply(set("A", true), &[]).unwrap();
        assert!(check_pair(&plugins, "A", "B").is_ok());
        assert!(check_pair(&plugins, "A", "A").is_err());
        for id in ["A", "B"] {
            plugins.apply(set(id, false), &[]).unwrap();
            assert!(check_pair(&plugins, "A", "B").is_err());
            plugins.apply(set(id, true), &[]).unwrap();
        }
    }
}
