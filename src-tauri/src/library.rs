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
    if !position.matches_source(path) {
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
    rustsync::plugins::library::validate_cover(&name, bytes.len()).map_err(message)?;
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

// Serialize publication with permission changes and repository removal.
// Reads stay available while paused, but their results are checked again
// after blocking I/O in case the repository was replaced or access revoked.
async fn with_metadata<T: Send + 'static>(
    desktop: &Desktop,
    id: &str,
    writing: bool,
    operation: impl FnOnce(&FolderReplica) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let _guard = if writing {
        Some(desktop.folder_changes.lock().await)
    } else {
        None
    };
    authorize(desktop, id)?;
    let repo = desktop.repository(id).await?;
    if writing {
        repo.require_running()?;
    }
    let current = repo.clone();
    let result = async_runtime::spawn_blocking(move || operation(&current.folder))
        .await
        .map_err(message)??;
    if !writing {
        if !Arc::ptr_eq(&repo, &desktop.repository(id).await?) {
            return Err("作品仓库已变化".into());
        }
        authorize(desktop, id)?;
    }
    Ok(result)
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
    with_metadata(&desktop, &id, true, move |folder| {
        folder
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
}

#[tauri::command]
pub(super) async fn media_records(
    desktop: State<'_, Desktop>,
    id: String,
    paths: Vec<String>,
) -> Result<Vec<serde_json::Value>, String> {
    with_metadata(&desktop, &id, false, move |folder| {
        folder.media_records(&paths).map_err(message)
    })
    .await
}

#[tauri::command]
pub(super) async fn media_record(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    expected: Option<String>,
    patch: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    with_metadata(&desktop, &id, patch.is_some(), move |folder| {
        folder
            .media_record(&path, expected.as_deref(), patch)
            .map_err(message)
    })
    .await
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
    fn metadata_checks_permissions_after_reads_and_serializes_writes() {
        use super::{Desktop, FolderReplica, Receiver, async_runtime, with_metadata};
        use std::sync::Arc;

        async_runtime::block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("books");
            std::fs::create_dir(&root).unwrap();
            let device = Receiver::open_device(&tmp.path().join("device")).unwrap();
            let folder = FolderReplica::open(&device, &root).unwrap();
            folder.initialize_files().unwrap();
            let pairing = folder.create_repository().await.unwrap();
            let desktop = Arc::new(Desktop {
                settings_path: tmp.path().join("desktop.json"),
                preferences: Default::default(),
                listener: Default::default(),
                repositories: Default::default(),
                folder_changes: Default::default(),
                startup: tokio::sync::watch::channel(Some(Vec::new())).0,
            });
            desktop
                .register_folder("A".into(), folder, pairing)
                .await
                .unwrap();
            let toggle = |d: &Desktop, enabled| {
                d.preferences
                    .lock()
                    .unwrap()
                    .plugins
                    .apply(
                        Request::Set {
                            plugin: "org.rustsync.library".into(),
                            repo: Some("A".into()),
                            enabled: Some(enabled),
                            values: None,
                        },
                        &[],
                    )
                    .unwrap();
            };
            toggle(&desktop, true);
            let during = Arc::clone(&desktop);
            with_metadata(&desktop, "A", true, move |_| {
                assert!(during.folder_changes.try_lock().is_err());
                Ok(())
            })
            .await
            .unwrap();
            let repo = desktop.repository("A").await.unwrap();
            repo.registration.lock().unwrap().take();
            assert_eq!(
                with_metadata(&desktop, "A", true, |_| Ok(()))
                    .await
                    .unwrap_err(),
                "此仓库已暂停，请先恢复同步"
            );
            let during = Arc::clone(&desktop);
            let result = with_metadata(&desktop, "A", false, move |_| {
                let _guard = during.folder_changes.try_lock().unwrap();
                toggle(&during, false);
                Ok("private metadata")
            })
            .await;
            assert_eq!(result.unwrap_err(), "此仓库未启用媒体库");
        });
    }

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
