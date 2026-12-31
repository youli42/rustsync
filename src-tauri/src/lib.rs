use rustsync::SharedConnection;
include!("../../src/control.rs");
use tauri::{
    Manager, State, async_runtime,
    ipc::{Channel, Response},
};

#[cfg(desktop)]
#[derive(Default)]
struct ReaderContexts(std::sync::Mutex<std::collections::HashMap<String, String>>);

#[cfg(desktop)]
#[tauri::command]
fn reader_context(
    window: tauri::WebviewWindow,
    contexts: State<ReaderContexts>,
) -> Result<String, String> {
    contexts
        .0
        .lock()
        .map_err(message)?
        .get(window.label())
        .cloned()
        .ok_or_else(|| "阅读数据不可用".into())
}

#[cfg(desktop)]
#[tauri::command]
async fn open_reading_window(
    app: tauri::AppHandle,
    label: String,
    title: String,
    context: String,
) -> Result<(), String> {
    if !matches!(
        label.as_bytes().first(),
        Some(b'a'..=b'z') | Some(b'A'..=b'Z')
    ) || !label
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        || label.len() > 64
        || !label.starts_with("reader-")
        || context.len() > 32_000_000
    {
        return Err("invalid reader window request".into());
    }
    let contexts = app.state::<ReaderContexts>();
    if let Some(window) = app.get_webview_window(&label) {
        window.unminimize().map_err(message)?;
        window.set_title(&title).map_err(message)?;
        window.show().map_err(message)?;
        window.set_focus().map_err(message)?;
        return Ok(());
    }
    contexts
        .0
        .lock()
        .map_err(message)?
        .insert(label.clone(), context);
    let window = tauri::WebviewWindowBuilder::new(
        &app,
        &label,
        tauri::WebviewUrl::App("reading.html".into()),
    )
    .title(title)
    .inner_size(1040.0, 760.0)
    .min_inner_size(640.0, 480.0)
    .build()
    .map_err(|err| {
        if let Ok(mut map) = contexts.0.lock() {
            map.remove(&label);
        }
        message(err)
    })?;
    let handle = app.clone();
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed)
            && let Ok(mut map) = handle.state::<ReaderContexts>().0.lock()
        {
            map.remove(&label);
        }
    });
    window.set_focus().map_err(message)
}

#[cfg(any(target_os = "android", test))]
mod android;
#[cfg(windows)]
mod cloud;
mod imports;
mod preview;
#[cfg(windows)]
mod startup;
#[cfg(windows)]
mod tray;

#[tauri::command]
async fn comic_info(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
) -> Result<String, String> {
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

#[tauri::command]
async fn reading_position(
    desktop: State<'_, Desktop>,
    id: String,
    work: String,
    device: String,
    expected: Option<String>,
    update: Option<rustsync::ReadingPosition>,
) -> Result<serde_json::Value, String> {
    let repo = desktop.repository(&id).await?;
    if update.is_some() {
        repo.require_running()?;
    }
    async_runtime::spawn_blocking(move || {
        repo.folder
            .reading_position(&work, &device, expected.as_deref(), update)
            .map_err(message)
    })
    .await
    .map_err(message)?
}

#[tauri::command]
async fn create_repo_directory(
    desktop: State<'_, Desktop>,
    id: String,
    directory: String,
    name: String,
) -> Result<(), String> {
    let repo = desktop.repository(&id).await?;
    repo.require_running()?;
    async_runtime::spawn_blocking(move || {
        repo.folder
            .create_directory(&directory, &name)
            .map_err(message)
    })
    .await
    .map_err(message)?
}

#[tauri::command]
async fn import_cover(
    desktop: State<'_, Desktop>,
    id: String,
    directory: String,
    name: String,
    bytes: Vec<u8>,
) -> Result<(), String> {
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
async fn prepare_reading(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    expected: Option<String>,
    kind: String,
    new_id: String,
    duplicate: Option<String>,
) -> Result<serde_json::Value, String> {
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
async fn media_record(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    expected: Option<String>,
    patch: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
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
async fn reading_page(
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
    let repo = desktop.repository(&id).await?;
    async_runtime::spawn_blocking(move || {
        preview::reading_page(repo.folder.open_download(&path).map_err(message)?, page)
    })
    .await
    .map_err(message)?
}

#[tauri::command]
fn login_start(enabled: Option<bool>) -> Result<bool, String> {
    #[cfg(windows)]
    return startup::login(enabled);
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Ok(false)
    }
}
#[cfg(windows)]
mod working_tree;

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
    desktop
        .repository(&id)
        .await?
        .folder
        .ensure_history_body(version)
        .await
        .map_err(message)?;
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

#[cfg(any(desktop, target_os = "android"))]
#[tauri::command]
async fn open_file(desktop: State<'_, Desktop>, id: String, path: String) -> Result<(), String> {
    let local = local_file(&desktop, &id, &path).await?;
    desktop
        .repository(&id)
        .await?
        .folder
        .touch(&path)
        .map_err(message)?;
    #[cfg(target_os = "android")]
    return desktop.storage.open_file(&local).await;
    #[cfg(desktop)]
    open::that_detached(local).map_err(message)
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn network_permission(
    desktop: State<'_, Desktop>,
    manage: bool,
) -> Result<serde_json::Value, String> {
    desktop.storage.network_permission(manage).await
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn scan_invitation(desktop: State<'_, Desktop>) -> Result<serde_json::Value, String> {
    desktop.storage.scan_invitation().await
}

#[cfg(target_os = "android")]
#[tauri::command]
async fn storage_permission(
    desktop: State<'_, Desktop>,
    receiver: State<'_, Receiver>,
    manage: bool,
) -> Result<serde_json::Value, String> {
    let status = desktop.storage.permission(manage).await?;
    if status["granted"] == true {
        // A cold start without storage access skipped public folders. Reopen
        // only those missing sessions, keeping existing listeners intact.
        let _guard = desktop.folder_changes.lock().await;
        if desktop.startup.borrow().is_some() {
            let mut prefs = desktop.preferences.lock().unwrap().clone();
            let running = desktop.repositories.lock().await;
            let private = desktop.settings_path.parent().unwrap().join("Sync");
            prefs.repositories.retain(|id, repo| {
                !running.contains_key(id) && repo.directory.parent() != Some(private.as_path())
            });
            drop(running);
            if !prefs.repositories.is_empty() || !prefs.removals.is_empty() {
                restore(&desktop, &receiver, prefs).await;
            }
        }
    }
    Ok(status)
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
    schedule(&handle.state::<Desktop>(), &handle.state::<Receiver>()).await;
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    #[cfg(windows)]
    let Some((context, event)) = startup::start(context) else {
        return;
    };
    let builder = tauri::Builder::default();
    #[cfg(desktop)]
    let builder = builder.manage(ReaderContexts::default());
    #[cfg(windows)]
    let builder = builder.on_window_event(tray::on_window_event);
    #[cfg(target_os = "android")]
    let builder = builder.plugin(android::storage::init());
    builder
        .register_asynchronous_uri_scheme_protocol("rsmedia", |_, request, responder| {
            async_runtime::spawn_blocking(move || {
                responder.respond(rustsync::plugin_io::media(
                    request.uri().path().trim_start_matches('/'),
                    request.method(),
                    request.headers(),
                ));
            });
        })
        .manage(DirectFeed::default())
        .manage(SharedFeed::default())
        .manage(async_runtime::Mutex::new(ComparisonCache::default()))
        .setup(move |app| {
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
            #[cfg(windows)]
            startup::listen(app.handle().clone(), event);
            #[cfg(windows)]
            if let Err(error) = tray::install(app.handle()) {
                tray::restore(app.handle());
                eprintln!("无法创建托盘，关闭窗口将退出 RustSync：{error}");
            }
            let handle = app.handle().clone();
            async_runtime::spawn(async move {
                #[cfg(target_os = "android")]
                android::background::take_over().await;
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
            #[cfg(desktop)]
            open_reading_window,
            #[cfg(desktop)]
            reader_context,
            comic_info,
            reading_position,
            import_cover,
            create_repo_directory,
            prepare_reading,
            media_record,
            reading_page,
            login_start,
            is_android,
            #[cfg(windows)]
            cloud::explorer_view,
            #[cfg(windows)]
            cloud::navigation::navigation_entries,
            #[cfg(windows)]
            cloud::navigation::set_navigation,
            #[cfg(windows)]
            cloud::navigation::set_other_navigation,
            #[cfg(windows)]
            cloud::navigation::unregister_navigation,
            #[cfg(windows)]
            cloud::resolve_explorer_deletes,
            device_id,
            watch_direct_peers,
            watch_shared_connections,
            network_settings,
            configure_listener,
            save_device,
            list_folders,
            forget_peer,
            startup_issues,
            stale_folders,
            forget_stale,
            transfer_status,
            invitation_mode,
            invitation_preview,
            set_sync_mode,
            set_sync_paused,
            sync_folder,
            join_share,
            set_backup_deleted,
            preview_file,
            preview_text,
            preview_wav,
            preview_video,
            card_thumbnail,
            download_file,
            cancel_download,
            set_availability,
            pin_paths,
            refresh_index_only,
            storage_options,
            plugin_manager,
            plugin_open,
            plugin_read,
            plugin_close,
            service_plugins,
            service_command,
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
            #[cfg(any(desktop, target_os = "android"))]
            open_file,
            index_sizes,
            #[cfg(target_os = "android")]
            storage_permission,
            #[cfg(target_os = "android")]
            network_permission,
            #[cfg(target_os = "android")]
            scan_invitation,
            #[cfg(any(desktop, target_os = "android"))]
            choose_folder,
            imports::import_files,
            #[cfg(target_os = "android")]
            imports::incoming_files,
            get_share_code,
            start_share,
            delete_repository,
            stop_share
        ])
        .run(context)
        .expect("start RustSync");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(desktop)]
    #[test]
    fn stale_registration_requires_confirmation_and_rechecks_membership() {
        async_runtime::block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let state = tmp.path().join("device");
            let device = Receiver::open_device(&state).unwrap();
            let root = tmp.path().join("work");
            fs::create_dir(&root).unwrap();
            let root = root.canonicalize().unwrap();
            fs::write(root.join("file"), b"keep").unwrap();
            let folder = FolderReplica::open(&device, &root).unwrap();
            let pairing = folder.create_repository().await.unwrap();
            let id = Receiver::repository_id(&pairing).unwrap();
            drop(folder);
            let desktop = Desktop {
                settings_path: state.join("desktop.json"),
                preferences: Default::default(),
                listener: Default::default(),
                repositories: Default::default(),
                folder_changes: Default::default(),
                startup: tokio::sync::watch::channel(Some(Vec::new())).0,
            };
            desktop
                .save(|p| {
                    p.repositories.insert(
                        id.clone(),
                        RepositoryConfig {
                            directory: root.clone(),
                            pairing,
                        },
                    );
                    p.paused.insert(id.clone());
                })
                .unwrap();
            assert!(stale_entries(&desktop).await.unwrap().is_empty());
            let meta = root.join(".RustSync");
            let backup = tmp.path().join("saved");
            fs::rename(&meta, &backup).unwrap();
            let saved = desktop.preferences.lock().unwrap().clone();
            restore(&desktop, &device, saved).await;
            assert!(!meta.exists(), "restore recreated missing metadata");
            let moved = tmp.path().join("offline");
            fs::rename(&root, &moved).unwrap();
            assert!(stale_entries(&desktop).await.unwrap().is_empty());
            fs::rename(&moved, &root).unwrap();
            fs::create_dir(&meta).unwrap();
            fs::write(meta.join("index.sqlite3"), b"corrupt").unwrap();
            assert!(stale_entries(&desktop).await.unwrap().is_empty());
            fs::rename(&meta, tmp.path().join("damaged")).unwrap();
            #[cfg(windows)]
            {
                desktop
                    .preferences
                    .lock()
                    .unwrap()
                    .mount_cleanup
                    .insert(id.clone());
                assert!(stale_entries(&desktop).await.unwrap().is_empty());
                desktop
                    .preferences
                    .lock()
                    .unwrap()
                    .mount_cleanup
                    .remove(&id);
            }
            assert_eq!(
                stale_entries(&desktop).await.unwrap(),
                vec![(id.clone(), root.clone())]
            );
            assert!(!meta.exists());
            assert!(
                unregister_stale(&desktop, id.clone(), root.clone(), false)
                    .await
                    .is_err()
            );
            assert!(
                unregister_stale(&desktop, id.clone(), root.join("child"), true)
                    .await
                    .is_err()
            );
            fs::rename(&backup, &meta).unwrap();
            assert!(
                unregister_stale(&desktop, id.clone(), root.clone(), true)
                    .await
                    .is_err()
            );
            fs::rename(&meta, &backup).unwrap();
            assert!(
                FolderReplica::open(&device, &root)
                    .unwrap()
                    .repository_pairing()
                    .unwrap()
                    .is_none()
            );
            assert!(desktop.check_overlap(&root).is_err());
            unregister_stale(&desktop, id.clone(), root.clone(), true)
                .await
                .unwrap();
            assert!(desktop.check_overlap(&root).is_ok());
            let prefs: Preferences =
                serde_json::from_slice(&fs::read(&desktop.settings_path).unwrap()).unwrap();
            assert!(!prefs.repositories.contains_key(&id) && !prefs.paused.contains(&id));
            assert_eq!(fs::read(root.join("file")).unwrap(), b"keep");
            assert!(meta.exists());
        });
    }

    #[cfg(desktop)]
    #[test]
    fn recover_interrupted_repository_deletion() {
        async_runtime::block_on(async {
            for phase in [
                "intent",
                "renamed",
                "committed",
                "partial",
                #[cfg(windows)]
                "case_changed",
                "empty",
                "cleaned",
                "conflict",
                "unknown",
            ] {
                let tmp = tempfile::tempdir().unwrap();
                let state = tmp.path().join("device");
                let device = Receiver::open_device(&state).unwrap();
                let work = tmp.path().join("work");
                fs::create_dir(&work).unwrap();
                fs::write(work.join("file"), b"keep").unwrap();
                let folder = FolderReplica::open(&device, &work).unwrap();
                let pairing = folder.create_repository().await.unwrap();
                let id = Receiver::repository_id(&pairing).unwrap();
                let config = RepositoryConfig {
                    directory: folder.directory.clone(),
                    pairing: pairing.clone(),
                };
                let slot = tempfile::Builder::new()
                    .prefix(".RustSync-removing-")
                    .rand_bytes(16)
                    .tempdir_in(&config.directory)
                    .unwrap()
                    .keep();
                let open = |prefs| Desktop {
                    settings_path: state.join("desktop.json"),
                    preferences: Mutex::new(prefs),
                    listener: Default::default(),
                    repositories: Default::default(),
                    folder_changes: Default::default(),
                    startup: tokio::sync::watch::channel(None).0,
                };
                let original = open(Preferences::default());
                original
                    .save(|prefs| {
                        prefs.repositories.insert(id.clone(), config.clone());
                        prefs.paused.insert(id.clone());
                        prefs.removals.insert(
                            id.clone(),
                            PendingRemoval {
                                config,
                                slot: slot.clone(),
                                committed: false,
                            },
                        );
                    })
                    .unwrap();
                if phase != "intent" {
                    folder.stage_removal(&pairing, &slot).unwrap();
                }
                let committed = matches!(
                    phase,
                    "committed" | "partial" | "case_changed" | "empty" | "cleaned" | "unknown"
                );
                if committed {
                    original
                        .save(|prefs| {
                            prefs.repositories.remove(&id);
                            prefs.paused.remove(&id);
                            prefs.removals.get_mut(&id).unwrap().committed = true;
                        })
                        .unwrap();
                }
                let staged = slot.join(".RustSync");
                #[cfg(windows)]
                if phase == "case_changed" {
                    fs::rename(staged.join("index.sqlite3"), staged.join("renaming")).unwrap();
                    fs::rename(staged.join("renaming"), staged.join("INDEX.SQLITE3")).unwrap();
                    assert!(staged.join("index.sqlite3").is_file());
                }
                if matches!(phase, "partial" | "case_changed") {
                    fs::create_dir_all(staged.join("blocks/ab")).unwrap();
                    fs::write(staged.join("blocks/ab/chunk"), b"remaining").unwrap();
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::OpenOptionsExt;
                        let _locked = fs::File::options()
                            .read(true)
                            .share_mode(0)
                            .open(staged.join("blocks/ab/chunk"))
                            .unwrap();
                        assert!(
                            original.preferences.lock().unwrap().removals[&id]
                                .resolve()
                                .is_err()
                        );
                        assert!(staged.join("index.sqlite3").is_file());
                    }
                }
                if matches!(phase, "empty" | "unknown") {
                    fs::remove_dir_all(&staged).unwrap();
                    fs::create_dir(&staged).unwrap();
                    if phase == "unknown" {
                        fs::write(staged.join("foreign"), b"keep").unwrap();
                    }
                }
                if phase == "cleaned" {
                    original.preferences.lock().unwrap().removals[&id]
                        .resolve()
                        .unwrap();
                }
                if phase == "conflict" {
                    fs::create_dir(work.join(".RustSync")).unwrap();
                    fs::write(work.join(".RustSync/new"), b"new").unwrap();
                }
                // Crash boundary: drop all in-memory state, then use the real startup path.
                drop((original, folder, device));
                let device = Receiver::open_device(&state).unwrap();
                let mut prefs: Preferences =
                    serde_json::from_slice(&fs::read(state.join("desktop.json")).unwrap()).unwrap();
                prefs.retain_repositories();
                let restarted = open(prefs.clone());
                restore(&restarted, &device, prefs).await;
                let saved: Preferences =
                    serde_json::from_slice(&fs::read(state.join("desktop.json")).unwrap()).unwrap();
                assert_eq!(fs::read(work.join("file")).unwrap(), b"keep");
                if phase == "unknown" {
                    assert!(saved.removals.contains_key(&id));
                    assert_eq!(fs::read(staged.join("foreign")).unwrap(), b"keep");
                } else if phase == "conflict" {
                    assert!(slot.join(".RustSync/index.sqlite3").is_file());
                    assert!(saved.removals.contains_key(&id));
                    assert_eq!(fs::read(work.join(".RustSync/new")).unwrap(), b"new");
                    assert!(restarted.repositories.lock().await.is_empty());
                } else {
                    assert!(!slot.exists(), "{phase}");
                    assert!(saved.removals.is_empty(), "{phase}");
                    assert_eq!(
                        restarted.repositories.lock().await.contains_key(&id),
                        !committed,
                        "{phase}"
                    );
                    assert_eq!(
                        work.join(".RustSync/index.sqlite3").exists(),
                        !committed,
                        "{phase}"
                    );
                }
            }
        });
    }

    #[cfg(desktop)]
    #[test]
    fn pending_join_survives_restart_and_can_be_cancelled() {
        async_runtime::block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let source = root.join("source");
            let directory = root.join("received");
            fs::create_dir(&source).unwrap();
            fs::create_dir(&directory).unwrap();
            let server = Receiver::open_device(&root.join("server")).unwrap();
            let node = server
                .start_peer("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let origin = FolderReplica::open(&server, &source).unwrap();
            origin.create_repository().await.unwrap();
            let _share = origin.serve();
            let code = origin.share_code(ShareCodeKind::Temporary).await.unwrap();
            let addr = node.bound();
            node.stop().await.unwrap();

            let state = root.join("state");
            let device = Receiver::open_device(&state).unwrap();
            let settings_path = state.join("desktop.json");
            let open = |prefs| Desktop {
                settings_path: settings_path.clone(),
                preferences: Mutex::new(prefs),
                listener: Default::default(),
                repositories: Default::default(),
                folder_changes: Default::default(),
                startup: tokio::sync::watch::channel(None).0,
            };
            let desktop = open(Preferences::default());
            let add = |code, dir| {
                queue_join(
                    &desktop,
                    &device,
                    code,
                    dir,
                    SyncMode::Selective,
                    None,
                    None,
                )
            };
            assert!(add("RS4-invalid".into(), directory.clone()).await.is_err());
            assert!(invitation_preview("RS4-invalid".into()).await.is_err());
            let (preview_id, mode) = invitation_preview(code.clone()).await.unwrap();
            assert_eq!(mode, Some(origin.sync_mode().unwrap()));
            assert!(!settings_path.exists());
            let id =
                tokio::time::timeout(Duration::from_secs(2), add(code.clone(), directory.clone()))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(id, preview_id);
            assert!(add(code.clone(), directory.clone()).await.is_err());
            assert!(
                desktop
                    .check_overlap(&directory.canonicalize().unwrap().join("child"))
                    .is_err()
            );
            assert!(desktop.repository(&id).await.is_err());
            poll_joins(&desktop, &device).await;
            change_pause(&desktop, &id, true).await.unwrap();
            drop(desktop);

            let mut prefs: Preferences =
                serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
            prefs.retain_repositories();
            let desktop = open(prefs.clone());
            restore(&desktop, &device, prefs).await;
            let list = folder_list(&desktop).await.unwrap();
            assert_eq!(list.len(), 1);
            assert!(list[0].paused && list[0].pending && list[0].index.is_none());
            assert_eq!(list[0].sync_mode, SyncMode::Selective);
            assert!(!serde_json::to_string(&list).unwrap().contains(&code));
            change_pause(&desktop, &id, false).await.unwrap();
            poll_joins(&desktop, &device).await;
            remove_share(&desktop, id, true).await.unwrap();
            assert!(folder_list(&desktop).await.unwrap().is_empty());
            assert!(!fs::read_to_string(settings_path).unwrap().contains(&code));
            assert!(
                FolderReplica::open(&device, &directory)
                    .unwrap()
                    .repository_pairing()
                    .unwrap()
                    .is_none()
            );

            // A later member can authorize the queued join after the issuer goes offline.
            let node = server.start_peer(addr).await.unwrap();
            let other = Receiver::open_device(&root.join("other")).unwrap();
            let online = other
                .start_peer("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let other_dir = root.join("other-files");
            fs::create_dir(&other_dir).unwrap();
            let member = FolderReplica::open(&other, &other_dir).unwrap();
            member.join_repository(&code).await.unwrap();
            let _active = member.serve();
            node.stop().await.unwrap();
            device.set_direct_hosts(&[online.bound()]).unwrap();
            let id = queue_join(
                &desktop,
                &device,
                code,
                directory,
                SyncMode::Full,
                None,
                None,
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    poll_joins(&desktop, &device).await;
                    let list = folder_list(&desktop).await.unwrap();
                    assert!(list[0].join_error.is_none());
                    if !list[0].pending {
                        assert!(list[0].index.is_some());
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
            remove_share(&desktop, id, false).await.unwrap();
        });
    }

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
            "webdav": { (id.clone()): {"enabled": true, "key": "legacy"}, "wrong": {} },
            "services": { (id.clone()): {"future.plugin": {"v": 2}} },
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
        let saved = serde_json::to_value(&prefs).unwrap();
        assert!(saved.get("webdav").is_none());
        assert_eq!(prefs.services.len(), 1);
        assert_eq!(prefs.services[&id]["org.rustsync.webdav"]["key"], "legacy");
        assert_eq!(prefs.services[&id]["future.plugin"]["v"], 2);
        let dav = "org.rustsync.webdav";
        assert!(!Preferences::default().plugins.enabled(dav));
        assert!(prefs.plugins.enabled(dav));
        prefs.plugins.disabled.insert(dav.into());
        prefs.retain_repositories();
        assert!(!prefs.plugins.enabled(dav));
        assert!(!prefs.active_services(&id).unwrap().contains_key(dav));
        prefs.plugins.enabled_builtins.remove(dav);
        prefs.plugins.disabled.remove(dav);
        prefs
            .plugins
            .overrides
            .entry(id.clone())
            .or_default()
            .entry(dav.into())
            .or_default()
            .enabled = Some(true);
        let mut restarted: Preferences =
            serde_json::from_value(serde_json::to_value(&prefs).unwrap()).unwrap();
        restarted.retain_repositories();
        assert!(!restarted.plugins.enabled(dav));
        assert!(restarted.active_services(&id).unwrap().contains_key(dav));
        assert!(!restarted.plugins.effective(dav, "unconfigured"));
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
