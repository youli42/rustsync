use super::*;

#[cfg(target_os = "android")]
#[tauri::command]
pub async fn incoming_files(
    desktop: State<'_, Desktop>,
    dismiss: Option<String>,
) -> Result<serde_json::Value, String> {
    desktop.storage.incoming(dismiss).await
}

#[tauri::command]
pub async fn import_files(
    desktop: State<'_, Desktop>,
    window: tauri::WebviewWindow,
    id: String,
    directory: String,
    ticket: Option<String>,
) -> Result<(usize, Vec<String>), String> {
    let repo = desktop.repository(&id).await?;
    repo.require_running()?;
    #[cfg(desktop)]
    let files: Vec<(String, PathBuf)> = {
        if ticket.is_some() {
            return Err("请使用文件选择器".into());
        }
        async_runtime::spawn_blocking(move || {
            rfd::FileDialog::new()
                .set_parent(&window)
                .set_title("添加文件")
                .pick_files()
                .unwrap_or_default()
                .into_iter()
                .map(|path| {
                    let name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    (name, path)
                })
                .collect()
        })
        .await
        .map_err(message)?
    };
    #[cfg(target_os = "android")]
    let staging = tempfile::tempdir_in(
        window
            .app_handle()
            .path()
            .app_cache_dir()
            .map_err(message)?,
    )
    .map_err(message)?;
    #[cfg(target_os = "android")]
    let files: Vec<_> = desktop
        .storage
        .stage_files(staging.path(), ticket)
        .await?
        .into_iter()
        .enumerate()
        .map(|(i, name)| (name, staging.path().join(i.to_string())))
        .collect();
    let mut errors = Vec::new();
    let mut added = 0;
    for (name, path) in files {
        let target = repo.clone();
        let dir = directory.clone();
        let filename = name.clone();
        let result = async_runtime::spawn_blocking(move || -> Result<(), String> {
            let file = std::fs::File::open(path).map_err(message)?;
            let _sync = target.sync.blocking_lock();
            #[cfg(windows)]
            let _gate = target.cloud.gate.blocking_lock();
            target.require_running()?;
            target
                .folder
                .import_file(&dir, &filename, file)
                .map_err(message)
        })
        .await
        .map_err(message)?;
        match result {
            Ok(()) => added += 1,
            Err(error) => errors.push(format!("{name} · {error}")),
        }
    }
    Ok((added, errors))
}
