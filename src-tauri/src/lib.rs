use rustsync::SharedConnection;
include!("../../src/control.rs");
use tauri::{
    Manager, State, async_runtime,
    ipc::{Channel, Response},
};

#[cfg(any(target_os = "android", test))]
mod android;
#[cfg(windows)]
mod cloud;
mod preview;

#[derive(Default)]
struct DirectFeed(Mutex<Option<async_runtime::JoinHandle<()>>>);
#[derive(Default)]
struct SharedFeed(Mutex<Option<async_runtime::JoinHandle<()>>>);

#[tauri::command]
fn watch_direct_peers(
    receiver: State<'_, Receiver>,
    feed: State<'_, DirectFeed>,
    updates: Channel<Vec<String>>,
) -> Result<(), String> {
    let mut task = feed.0.lock().map_err(|error| error.to_string())?;
    if let Some(previous) = task.take() {
        previous.abort();
    }
    let mut peers = receiver.direct_peers();
    *task = Some(async_runtime::spawn(async move {
        loop {
            let active = peers.borrow_and_update().keys().cloned().collect();
            if updates.send(active).is_err() || peers.changed().await.is_err() {
                break;
            }
        }
    }));
    Ok(())
}

#[tauri::command]
fn watch_shared_connections(
    receiver: State<'_, Receiver>,
    feed: State<'_, SharedFeed>,
    updates: Channel<Vec<SharedConnection>>,
) -> Result<(), String> {
    let mut task = feed.0.lock().map_err(|error| error.to_string())?;
    if let Some(previous) = task.take() {
        previous.abort();
    }
    let mut connections = receiver.shared_connections();
    *task = Some(async_runtime::spawn(async move {
        loop {
            let active = connections.borrow_and_update().iter().cloned().collect();
            if updates.send(active).is_err() || connections.changed().await.is_err() {
                break;
            }
        }
    }));
    Ok(())
}

#[tauri::command]
async fn refresh_index_only(
    desktop: State<'_, Desktop>,
    id: String,
    finished: Channel<Option<String>>,
) -> Result<(), String> {
    let repo = desktop.repository(&id).await?;
    async_runtime::spawn(async move {
        let _guard = repo.sync.lock().await;
        if let Err(e) = repo.require_running() {
            let _ = finished.send(Some(e));
            return;
        }
        let result = repo.folder.sync_index_only(&repo.config.pairing).await;
        let _ = finished.send(result.err().map(message));
    });
    Ok(())
}

#[cfg(desktop)]
#[tauri::command]
async fn export_snapshot(
    window: tauri::WebviewWindow,
    desktop: State<'_, Desktop>,
    id: String,
    snapshot: i64,
    selection: Option<String>,
) -> Result<Option<String>, String> {
    let directory = repository_directory(&desktop, &id).await?;
    async_runtime::spawn_blocking(move || {
        let Some(parent) = rfd::FileDialog::new()
            .set_parent(&window)
            .set_title("导出到 RustSync 仓库之外的目录")
            .pick_folder()
        else {
            return Ok(None);
        };
        let name = rustsync::snapshots::export(&directory, snapshot, selection.as_deref(), &parent)
            .map_err(message)?;
        Ok(Some(format!("已导出到 {}", parent.join(name).display())))
    })
    .await
    .map_err(message)?
}

#[cfg(desktop)]
#[tauri::command]
async fn export_version(
    window: tauri::WebviewWindow,
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    version: i64,
) -> Result<Option<String>, String> {
    let dir = repository_directory(&desktop, &id).await?;
    let Some(parent) = async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_parent(&window)
            .set_title("选择仓库外的导出目录")
            .pick_folder()
    })
    .await
    .map_err(message)?
    else {
        return Ok(None);
    };
    let parent = parent.canonicalize().map_err(message)?;
    desktop.check_overlap(&parent)?;
    async_runtime::spawn_blocking(move || {
        rustsync::blocks::export_version(&dir, &path, version, &parent)
            .map(|p| Some(format!("已导出到 {}", p.display())))
            .map_err(message)
    })
    .await
    .map_err(message)?
}

#[cfg(any(desktop, test))]
fn reveal_directory(root: &Path, relative: &str, folder: bool) -> Result<PathBuf, String> {
    use std::path::Component;
    let relative = Path::new(relative);
    if relative.components().any(
        |part| !matches!(part, Component::Normal(name) if !name.eq_ignore_ascii_case(".RustSync")),
    ) {
        return Err("目录路径无效。".into());
    }
    let target = root.join(relative);
    let mut directory = if folder {
        target.as_path()
    } else {
        target.parent().unwrap_or(root)
    };
    loop {
        match directory.canonicalize() {
            Ok(full) if full.starts_with(root) && full.is_dir() => return Ok(full),
            Ok(full) if !full.starts_with(root) => return Err("目录路径超出共享文件夹。".into()),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(message(error)),
        }
        directory = directory
            .parent()
            .filter(|parent| parent.starts_with(root))
            .ok_or_else(|| "未找到本机目录。".to_owned())?;
    }
}

#[cfg(desktop)]
#[tauri::command]
async fn reveal_entry(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    folder: bool,
) -> Result<(), String> {
    let root = repository_directory(&desktop, &id).await?;
    #[cfg(windows)]
    let root = cloud::mounted(desktop.repository(&id).await?.as_ref())?.unwrap_or(root);
    async_runtime::spawn_blocking(move || {
        let directory = reveal_directory(&root, &path, folder)?;
        open::that_detached(directory).map_err(message)
    })
    .await
    .map_err(message)?
}

#[cfg(desktop)]
#[tauri::command]
async fn open_file(desktop: State<'_, Desktop>, id: String, path: String) -> Result<(), String> {
    let local = local_file(&desktop, &id, &path).await?;
    desktop
        .repository(&id)
        .await?
        .folder
        .touch(&path)
        .map_err(message)?;
    open::that_detached(local).map_err(message)
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn choose_folder(
    desktop: State<'_, Desktop>,
    receiving: bool,
) -> Result<Option<PathBuf>, String> {
    desktop.storage.choose(receiving).await
}

#[cfg(desktop)]
#[tauri::command]
async fn choose_folder(
    window: tauri::WebviewWindow,
    receiving: bool,
    explorer: Option<bool>,
) -> Result<Option<PathBuf>, String> {
    async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_parent(&window)
            .set_title(if explorer.unwrap_or(false) {
                "选择独立的本地空目录用于按需浏览"
            } else if receiving {
                "选择接收文件的存放位置"
            } else {
                "选择同步文件夹"
            })
            .pick_folder()
    })
    .await
    .map_err(message)
}

async fn run_scheduler(handle: tauri::AppHandle) {
    schedule(&handle.state::<Desktop>()).await;
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(target_os = "android")]
    let builder = builder.plugin(android::storage::init());
    builder
        .manage(DirectFeed::default())
        .manage(SharedFeed::default())
        .manage(async_runtime::Mutex::new(ComparisonCache::default()))
        .setup(|app| {
            let state = match std::env::var_os("RUSTSYNC_STATE_DIR") {
                Some(path) => path.into(),
                None => app.path().app_local_data_dir()?,
            };
            let receiver = Receiver::open_device(&state)?;
            let settings_path = state.canonicalize()?.join("desktop.json");
            let mut prefs = match fs::File::open(&settings_path) {
                Ok(file) => serde_json::from_reader::<_, Preferences>(file)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Preferences::default()
                }
                Err(error) => return Err(error.into()),
            };
            prefs.retain_repositories();
            receiver.set_direct_hosts(&prefs.hosts)?;
            receiver.configure_relay(prefs.relay, prefs.relay_kib);
            receiver.set_device_name(prefs.name.clone());
            app.manage(receiver.clone());
            app.manage(Desktop {
                #[cfg(target_os = "android")]
                storage: app
                    .state::<Arc<android::storage::Storage>>()
                    .inner()
                    .clone(),
                settings_path,
                preferences: Mutex::new(prefs.clone()),
                listener: Default::default(),
                repositories: Default::default(),
                folder_changes: Default::default(),
                startup: tokio::sync::watch::channel(None).0,
            });
            let handle = app.handle().clone();
            async_runtime::spawn(async move {
                let desktop = handle.state::<Desktop>();
                {
                    let mut listener = desktop.listener.lock().await;
                    match receiver.start_peer(prefs.bind).await {
                        Ok(node) => *listener = Some(node),
                        Err(error) => eprintln!("Start listener: {error:#}"),
                    }
                }
                {
                    let _guard = desktop.folder_changes.lock().await;
                    restore(&desktop, &receiver, prefs).await;
                }
                run_scheduler(handle.clone()).await;
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            is_android,
            #[cfg(windows)]
            cloud::explorer_view,
            #[cfg(windows)]
            cloud::resolve_explorer_deletes,
            device_id,
            watch_direct_peers,
            watch_shared_connections,
            network_settings,
            configure_listener,
            save_device,
            list_folders,
            startup_issues,
            transfer_status,
            invitation_mode,
            set_sync_mode,
            set_sync_paused,
            sync_folder,
            join_share,
            set_backup_deleted,
            preview_file,
            preview_text,
            preview_wav,
            card_thumbnail,
            download_file,
            cancel_download,
            set_availability,
            pin_paths,
            refresh_index_only,
            storage_options,
            version_timeline,
            version_document,
            #[cfg(desktop)]
            export_version,
            local_versions,
            local_snapshots,
            change_snapshot,
            snapshot_entries,
            compare_snapshots,
            comparison_page,
            #[cfg(desktop)]
            export_snapshot,
            verify_local_blocks,
            save_storage_options,
            rebuild_storage,
            delete_everywhere,
            rename_entry,
            #[cfg(desktop)]
            reveal_entry,
            #[cfg(desktop)]
            open_file,
            index_sizes,
            #[cfg(any(desktop, target_os = "android"))]
            choose_folder,
            get_share_code,
            start_share,
            stop_share
        ])
        .run(tauri::generate_context!())
        .expect("start RustSync");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_report_reaches_early_and_late_webviews() {
        async_runtime::block_on(async {
            let (tx, rx) = tokio::sync::watch::channel(None);
            let waiting = async_runtime::spawn(startup_report(rx));
            let expected = vec!["pending rename".to_owned()];
            tx.send_replace(Some(expected.clone()));
            assert_eq!(waiting.await.unwrap().unwrap(), expected);
            assert_eq!(startup_report(tx.subscribe()).await.unwrap(), expected);
        });
    }

    #[test]
    fn startup_discards_publisher_config_and_mismatched_repository_ids() {
        let temp = tempfile::tempdir().unwrap();
        let device = Receiver::open_device(temp.path()).unwrap();
        let id = device.device_id().unwrap();
        let pairing = format!("rs3-{id}");
        let mut prefs: Preferences = serde_json::from_value(serde_json::json!({
            "name": "local",
            "published": ["old-publisher"],
            "received": {
                "old": { "directory": "old-client", "pairing": format!("{id}@127.0.0.1:48222") },
                "wrong": { "directory": "wrong", "pairing": pairing },
                (id.clone()): { "directory": "valid", "pairing": pairing }
            }
        }))
        .unwrap();
        prefs.retain_repositories();
        assert_eq!(prefs.repositories.len(), 1);
        assert_eq!(prefs.repositories[&id].directory, PathBuf::from("valid"));
        assert_eq!(prefs.name, "local");
        assert!(
            serde_json::to_value(&prefs)
                .unwrap()
                .get("published")
                .is_none()
        );
    }

    #[test]
    fn file_location_preserves_spaces_commas_and_falls_back_for_missing_folders() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let directory = root.join("资料, 2026");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("检查 1.png"), b"test").unwrap();

        assert_eq!(
            reveal_directory(&root, "资料, 2026/检查 1.png", false).unwrap(),
            directory
        );
        assert_eq!(
            reveal_directory(&root, "资料, 2026", true).unwrap(),
            directory
        );
        assert_eq!(
            reveal_directory(&root, "资料, 2026/不存在/检查 2.png", false).unwrap(),
            directory
        );
        assert!(reveal_directory(&root, "../other.txt", false).is_err());
    }
}
