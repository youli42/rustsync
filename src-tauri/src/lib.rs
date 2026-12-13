use std::{
    collections::BTreeMap,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use rustsync::{
    Availability, FolderReplica, FolderSyncReport, HostedShare, IndexSnapshot, PeerNode, Receiver,
    ReplicaRegistration, ShareCodeKind, ShareInfo, SharedConnection, StorageOptions, SyncMode,
    TransferSnapshot,
};
use serde::{Deserialize, Serialize};
use tauri::{
    Manager, State, async_runtime,
    ipc::{Channel, Response},
};

#[cfg(any(target_os = "android", test))]
mod android;

#[derive(Default)]
struct DirectFeed(Mutex<Option<async_runtime::JoinHandle<()>>>);
#[derive(Default)]
struct SharedFeed(Mutex<Option<async_runtime::JoinHandle<()>>>);

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Preferences {
    bind: SocketAddr,
    hosts: Vec<SocketAddr>,
    relay: bool,
    relay_kib: u32,
    name: String,
    published: Vec<PathBuf>,
    received: BTreeMap<String, IncomingConfig>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([0, 0, 0, 0], 48222)),
            hosts: Vec::new(),
            name: std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .ok()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "RustSync".into()),
            relay: true,
            relay_kib: 0,
            published: Vec::new(),
            received: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct IncomingConfig {
    directory: PathBuf,
    pairing: String,
}

struct Incoming {
    config: IncomingConfig,
    folder: FolderReplica,
    sync: async_runtime::Mutex<()>,
    _registration: ReplicaRegistration,
}

impl Incoming {
    fn new(folder: FolderReplica, config: IncomingConfig) -> Self {
        let registration = folder.serve();
        Self {
            config,
            folder,
            sync: async_runtime::Mutex::new(()),
            _registration: registration,
        }
    }

    async fn sync(&self, force: bool) -> Result<FolderSyncReport, String> {
        let _guard = self.sync.lock().await;
        let backup_deleted = self.folder.backup_deleted().map_err(message)?;
        self.folder
            .sync(&self.config.pairing, backup_deleted, force)
            .await
            .map_err(message)
    }
}

struct Desktop {
    #[cfg(target_os = "android")]
    storage: Arc<android::storage::Storage>,
    settings_path: PathBuf,
    preferences: Mutex<Preferences>,
    listener: async_runtime::Mutex<Option<PeerNode>>,
    published: async_runtime::Mutex<BTreeMap<String, Arc<HostedShare>>>,
    received: async_runtime::Mutex<BTreeMap<String, Arc<Incoming>>>,
    folder_changes: async_runtime::Mutex<()>,
}

impl Desktop {
    fn save(&self, update: impl FnOnce(&mut Preferences)) -> Result<(), String> {
        let mut current = self.preferences.lock().unwrap();
        let mut next = current.clone();
        update(&mut next);
        let mut temp = tempfile::NamedTempFile::new_in(self.settings_path.parent().unwrap())
            .map_err(message)?;
        serde_json::to_writer(&mut temp, &next).map_err(message)?;
        temp.as_file().sync_all().map_err(message)?;
        temp.persist(&self.settings_path).map_err(message)?;
        *current = next;
        Ok(())
    }

    async fn sync_directory(&self, directory: &Path, _receiving: bool) -> Result<PathBuf, String> {
        #[cfg(target_os = "android")]
        {
            if directory.is_absolute() {
                return self.storage.resolve(directory, _receiving).await;
            }
            android::sync_directory(self.settings_path.parent().unwrap(), directory)
        }
        #[cfg(not(target_os = "android"))]
        directory.canonicalize().map_err(message)
    }

    fn check_overlap(&self, directory: &Path) -> Result<(), String> {
        let config = self.preferences.lock().unwrap();
        if config
            .published
            .iter()
            .chain(config.received.values().map(|entry| &entry.directory))
            .any(|other| directory.starts_with(other) || other.starts_with(directory))
        {
            return Err("同步目录不能重叠，请选择其他目录。".into());
        }
        if self.settings_path.starts_with(directory) {
            return Err("同步目录不能包含应用数据目录。".into());
        }
        Ok(())
    }

    async fn incoming(&self, id: &str) -> Result<Arc<Incoming>, String> {
        self.received
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| "同步文件夹已停止。".into())
    }

    // Creating, joining and restarting all use the same scheduler and
    // registration. Published entries are retained for older configurations.
    async fn register_folder(
        &self,
        id: String,
        folder: FolderReplica,
        pairing: String,
    ) -> Result<(), String> {
        let config = IncomingConfig {
            directory: folder.directory.clone(),
            pairing,
        };
        self.save(|prefs| {
            prefs.received.insert(id.clone(), config.clone());
        })?;
        self.received
            .lock()
            .await
            .insert(id, Arc::new(Incoming::new(folder, config)));
        Ok(())
    }
}

fn message(error: impl std::fmt::Display) -> String {
    format!("{error:#}")
}

#[derive(Serialize)]
struct NetworkSettings {
    relay: bool,
    relay_kib: u32,
    bind: SocketAddr,
    actual: Option<SocketAddr>,
    hosts: Vec<SocketAddr>,
    name: String,
}

#[tauri::command]
async fn network_settings(desktop: State<'_, Desktop>) -> Result<NetworkSettings, String> {
    let listener = desktop.listener.lock().await;
    let prefs = desktop.preferences.lock().unwrap();
    Ok(NetworkSettings {
        relay: prefs.relay,
        relay_kib: prefs.relay_kib,
        bind: prefs.bind,
        actual: listener.as_ref().map(PeerNode::bound),
        hosts: prefs.hosts.clone(),
        name: prefs.name.clone(),
    })
}

#[tauri::command]
async fn configure_listener(
    desktop: State<'_, Desktop>,
    receiver: State<'_, Receiver>,
    bind: SocketAddr,
) -> Result<(), String> {
    let mut listener = desktop.listener.lock().await;
    let previous = desktop.preferences.lock().unwrap().bind;
    if previous == bind && listener.is_some() {
        return Ok(());
    }
    if let Some(node) = listener.take() {
        node.stop().await.map_err(message)?;
    }
    let result = match receiver.start_peer(bind).await {
        Ok(node) => match desktop.save(|prefs| prefs.bind = bind) {
            Ok(()) => {
                *listener = Some(node);
                return Ok(());
            }
            Err(error) => {
                let _ = node.stop().await;
                error
            }
        },
        Err(error) => message(error),
    };
    *listener = receiver.start_peer(previous).await.ok();
    Err(result)
}

#[tauri::command]
fn save_device(
    desktop: State<'_, Desktop>,
    receiver: State<'_, Receiver>,
    name: String,
    hosts: Vec<SocketAddr>,
    relay: bool,
    relay_kib: u32,
) -> Result<(), String> {
    let name = name.trim();
    if name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err("设备名称最多 80 个字符，且不能包含控制字符。".into());
    }
    if hosts.len() > 32
        || hosts
            .iter()
            .any(|addr| addr.port() == 0 || addr.ip().is_unspecified() || addr.ip().is_multicast())
    {
        return Err("请输入可访问的 IP 和监听端口，最多 32 个地址。".into());
    }
    let name = if name.is_empty() {
        Preferences::default().name
    } else {
        name.to_owned()
    };
    desktop.save(|prefs| {
        prefs.name = name.clone();
        prefs.hosts = hosts.clone();
        prefs.relay = relay;
        prefs.relay_kib = relay_kib;
    })?;
    receiver.configure_relay(relay, relay_kib);
    receiver.set_device_name(name);
    receiver.set_direct_hosts(&hosts).map_err(message)
}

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
fn is_android() -> bool {
    cfg!(target_os = "android")
}

#[tauri::command]
fn device_id(receiver: State<'_, Receiver>) -> Result<String, String> {
    receiver.device_id().map_err(message)
}

#[tauri::command]
fn transfer_status(receiver: State<'_, Receiver>) -> TransferSnapshot {
    receiver.transfer_status()
}

#[tauri::command]
fn invitation_mode(pairing: String) -> Result<Option<SyncMode>, String> {
    Receiver::invitation_mode(&pairing).map_err(message)
}

#[derive(Serialize)]
struct ReceivedInfo {
    id: String,
    directory: PathBuf,
    backup_deleted: bool,
    sync_mode: SyncMode,
    index: IndexSnapshot,
}

#[tauri::command]
async fn list_folders(
    desktop: State<'_, Desktop>,
) -> Result<(Vec<ShareInfo>, Vec<ReceivedInfo>), String> {
    let published: Vec<_> = desktop.published.lock().await.values().cloned().collect();
    let mut local = Vec::with_capacity(published.len());
    for share in published {
        local.push(share.info().await.map_err(message)?);
    }
    let received = desktop.received.lock().await.clone();
    let remote = async_runtime::spawn_blocking(move || -> Result<_, String> {
        let mut remote = Vec::with_capacity(received.len());
        for (id, repo) in received {
            if let Some(index) = repo.folder.index().map_err(message)? {
                remote.push(ReceivedInfo {
                    id,
                    directory: repo.config.directory.clone(),
                    backup_deleted: repo.folder.backup_deleted().map_err(message)?,
                    sync_mode: repo.folder.sync_mode().map_err(message)?,
                    index,
                });
            }
        }
        Ok(remote)
    })
    .await
    .map_err(message)??;
    Ok((local, remote))
}

#[tauri::command]
async fn sync_folder(
    desktop: State<'_, Desktop>,
    id: String,
) -> Result<Option<FolderSyncReport>, String> {
    let hosted = desktop.published.lock().await.get(&id).cloned();
    if let Some(share) = hosted {
        share.refresh(true).await.map_err(message)?;
        return Ok(None);
    }
    desktop.incoming(&id).await?.sync(true).await.map(Some)
}

#[tauri::command]
async fn join_share(
    desktop: State<'_, Desktop>,
    receiver: State<'_, Receiver>,
    pairing: String,
    directory: PathBuf,
    mode: SyncMode,
) -> Result<Option<String>, String> {
    let _guard = desktop.folder_changes.lock().await;
    let directory = desktop.sync_directory(&directory, true).await?;
    let id = receiver.folder_id(&pairing).map_err(message)?;
    if desktop.received.lock().await.contains_key(&id) {
        return Err("此共享文件夹已添加。".into());
    }
    desktop.check_overlap(&directory)?;
    let folder = FolderReplica::open(&receiver, &directory).map_err(message)?;
    if let Some(index) = folder.index().map_err(message)?
        && receiver.folder_id(&index.peer).map_err(message)? != id
    {
        return Err("该目录已用于接收另一个共享，请选择其他目录。".into());
    }
    folder.set_sync_mode(mode).map_err(message)?;
    folder.join_directory(&pairing).await.map_err(message)?;
    let Some(index) = folder.index().map_err(message)? else {
        return Err("无法读取已加入的文件夹。".into());
    };
    desktop.register_folder(id, folder, index.peer).await?;
    Ok(None)
}

#[tauri::command]
async fn set_backup_deleted(
    desktop: State<'_, Desktop>,
    id: String,
    enabled: bool,
) -> Result<(), String> {
    if let Some(share) = desktop.published.lock().await.get(&id) {
        return share.set_backup_deleted(enabled).map_err(message);
    }
    let incoming = desktop.incoming(&id).await?;
    incoming.folder.set_backup_deleted(enabled).map_err(message)
}

#[tauri::command]
async fn set_sync_mode(
    desktop: State<'_, Desktop>,
    id: String,
    mode: SyncMode,
) -> Result<(), String> {
    {
        let published = desktop.published.lock().await;
        if let Some(share) = published.get(&id) {
            return share.set_sync_mode(mode).map_err(message);
        }
    }
    let incoming = desktop.incoming(&id).await?;
    let _guard = incoming.sync.lock().await;
    incoming.folder.set_sync_mode(mode).map_err(message)
}

async fn cached_preview(desktop: &Desktop, id: &str, path: &str) -> Result<Response, String> {
    let hosted = desktop.published.lock().await.get(id).cloned();
    let data = if let Some(share) = hosted {
        share.offline_preview(path)
    } else {
        desktop.incoming(id).await?.folder.offline_preview(path)
    };
    data.map(Response::new).map_err(message)
}

#[tauri::command]
async fn card_thumbnail(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
) -> Result<Response, String> {
    if let Ok(local) = local_file(&desktop, &id, &path).await
        && let Some(bytes) =
            async_runtime::spawn_blocking(move || rustsync::browser_thumbnail(&local))
                .await
                .map_err(message)?
    {
        return Ok(Response::new(bytes));
    }
    cached_preview(&desktop, &id, &path).await
}

#[tauri::command]
async fn preview_file(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
) -> Result<Response, String> {
    let path = match local_file(&desktop, &id, &path).await {
        Ok(local) => local,
        Err(_) => return cached_preview(&desktop, &id, &path).await,
    };
    async_runtime::spawn_blocking(move || {
        use std::io::Read;
        const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(
            extension.as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "avif" | "ico"
        ) {
            return Err("当前文件格式无法预览。".into());
        }
        let mut bytes = Vec::new();
        fs::File::open(path)
            .map_err(message)?
            .take(MAX_IMAGE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(message)?;
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err("图片超过预览大小上限。".into());
        }
        Ok(Response::new(bytes))
    })
    .await
    .map_err(message)?
}

#[tauri::command]
async fn cancel_download(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    queued: bool,
) -> Result<bool, String> {
    if let Some(share) = desktop.published.lock().await.get(&id) {
        return Ok(share.cancel_download(&path, queued));
    }
    Ok(desktop
        .incoming(&id)
        .await?
        .folder
        .cancel_download(&path, queued))
}

#[tauri::command]
async fn download_file(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    pinned: Option<bool>,
    inherit: Option<bool>,
) -> Result<u64, String> {
    let policy = if pinned.unwrap_or(false) {
        Availability::Pinned
    } else {
        Availability::Offline
    };
    let hosted = desktop.published.lock().await.get(&id).cloned();
    if let Some(share) = hosted {
        let bytes = share.download(&path).await.map_err(message)?;
        if !inherit.unwrap_or(false) {
            share.set_policy(&path, policy).map_err(message)?;
        }
        return Ok(bytes);
    }
    let repo = desktop.incoming(&id).await?;
    let bytes = repo.folder.download(&path).await.map_err(message)?;
    if !inherit.unwrap_or(false) {
        repo.folder.set_policy(&path, policy).map_err(message)?;
    }
    Ok(bytes)
}

#[tauri::command]
async fn set_availability(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    availability: Availability,
    defer_downloads: Option<bool>,
) -> Result<(), String> {
    let hosted = desktop.published.lock().await.get(&id).cloned();
    let incoming = if hosted.is_none() {
        Some(desktop.incoming(&id).await?)
    } else {
        None
    };
    let prefix = format!("{path}/");
    let files = if let Some(share) = &hosted {
        if availability == Availability::Online {
            share.ensure_release_peer().map_err(message)?;
        } else {
            share.set_policy(&path, availability).map_err(message)?;
        }
        share.info().await.map_err(message)?.entries
    } else if let Some(repo) = &incoming {
        repo.folder
            .set_policy(&path, availability)
            .map_err(message)?;
        repo.folder
            .index()
            .map_err(message)?
            .map_or_else(Vec::new, |index| index.files)
    } else {
        return Err("文件夹已停止。".into());
    };
    let mut error = None;
    for file in files
        .into_iter()
        .filter(|file| path.is_empty() || file.path == path || file.path.starts_with(&prefix))
    {
        if file.local == (availability != Availability::Online) {
            if file.local {
                let result = if let Some(share) = &hosted {
                    share.touch(&file.path)
                } else {
                    incoming.as_ref().unwrap().folder.touch(&file.path)
                };
                if let Err(failure) = result {
                    error = Some(message(failure));
                }
            }
            continue;
        }
        if defer_downloads.unwrap_or(false) && availability != Availability::Online {
            if let Some(repo) = &incoming {
                repo.folder.defer_download(&file.path);
            }
            continue;
        }
        let result = match (&hosted, &incoming, availability) {
            (Some(share), _, Availability::Online) => share.release(&file.path).await,
            (Some(share), _, _) => share.download(&file.path).await,
            (_, Some(repo), Availability::Online) => repo.folder.release(&file.path).await,
            (_, Some(repo), _) => repo.folder.download(&file.path).await,
            _ => unreachable!(),
        };
        if let Err(failure) = result {
            error = Some(message(failure));
        }
    }
    error.map_or(Ok(()), Err)?;
    // A failed release must not schedule a delayed removal on the next reconnect.
    if availability == Availability::Online
        && let Some(share) = hosted
    {
        share.set_policy(&path, availability).map_err(message)?;
    }
    Ok(())
}

#[tauri::command]
async fn refresh_index_only(
    desktop: State<'_, Desktop>,
    id: String,
    finished: Channel<Option<String>>,
) -> Result<(), String> {
    let hosted = desktop.published.lock().await.get(&id).cloned();
    if let Some(share) = hosted {
        async_runtime::spawn(async move {
            let result = share.refresh(false).await;
            let _ = finished.send(result.err().map(message));
        });
    } else {
        let repo = desktop.incoming(&id).await?;
        async_runtime::spawn(async move {
            let _guard = repo.sync.lock().await;
            let result = repo.folder.sync_index_only(&repo.config.pairing).await;
            let _ = finished.send(result.err().map(message));
        });
    }
    Ok(())
}

async fn block_directory(desktop: &Desktop, id: &str) -> Result<PathBuf, String> {
    if let Some(share) = desktop.published.lock().await.get(id).cloned() {
        return Ok(share.directory().to_owned());
    }
    Ok(desktop.incoming(id).await?.folder.directory.clone())
}

#[tauri::command]
async fn verify_local_blocks(
    desktop: State<'_, Desktop>,
    id: String,
) -> Result<rustsync::blocks::IntegrityReport, String> {
    let directory = block_directory(&desktop, &id).await?;
    async_runtime::spawn_blocking(move || rustsync::blocks::verify(&directory).map_err(message))
        .await
        .map_err(message)?
}

#[tauri::command]
async fn local_versions(
    desktop: State<'_, Desktop>,
    id: String,
    action: String,
    version: Option<i64>,
    before: Option<i64>,
) -> Result<rustsync::blocks::BlockStats, String> {
    let directory = block_directory(&desktop, &id).await?;
    async_runtime::spawn_blocking(move || {
        match action.as_str() {
            "list" => {}
            "restore" => rustsync::blocks::restore(&directory, version.ok_or("缺少版本")?)
                .map_err(message)?,
            "remove" => rustsync::blocks::remove_history(&directory, version.ok_or("缺少版本")?)
                .map_err(message)?,
            _ => return Err("未知操作".to_string()),
        }
        rustsync::blocks::history_page(&directory, before).map_err(message)
    })
    .await
    .map_err(message)?
}

#[tauri::command]
async fn storage_options(
    desktop: State<'_, Desktop>,
    id: String,
) -> Result<StorageOptions, String> {
    let hosted = desktop.published.lock().await.get(&id).cloned();
    if let Some(share) = hosted {
        return share.storage_options().map_err(message);
    }
    desktop
        .incoming(&id)
        .await?
        .folder
        .storage_options()
        .map_err(message)
}

#[tauri::command]
async fn save_storage_options(
    desktop: State<'_, Desktop>,
    id: String,
    options: StorageOptions,
) -> Result<(), String> {
    let hosted = desktop.published.lock().await.get(&id).cloned();
    if let Some(share) = hosted {
        return async_runtime::spawn_blocking(move || share.set_storage_options(options))
            .await
            .map_err(message)?
            .map_err(message);
    }
    let repo = desktop.incoming(&id).await?;
    async_runtime::spawn_blocking(move || repo.folder.set_storage_options(options))
        .await
        .map_err(message)?
        .map_err(message)
}

#[tauri::command]
async fn delete_everywhere(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    expected: BTreeMap<String, String>,
) -> Result<(), String> {
    let hosted = desktop.published.lock().await.get(&id).cloned();
    if let Some(share) = hosted {
        return share
            .delete_everywhere(&path, &expected)
            .await
            .map_err(message);
    }
    let repo = desktop.incoming(&id).await?;
    let _guard = repo.sync.lock().await;
    repo.folder
        .delete_everywhere(&path, &expected)
        .await
        .map_err(message)
}

#[tauri::command]
async fn rename_entry(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    name: String,
) -> Result<(), String> {
    if name.is_empty() || name.contains(['/', '\\']) {
        return Err("请输入单个有效名称。".into());
    }
    let destination = path
        .rsplit_once('/')
        .map_or_else(|| name.to_owned(), |(parent, _)| format!("{parent}/{name}"));
    if destination == path {
        return Ok(());
    }
    let hosted = desktop.published.lock().await.get(&id).cloned();
    if let Some(share) = hosted {
        return share.rename(&path, &destination).await.map_err(message);
    }
    let incoming = desktop.incoming(&id).await?;
    let _sync = incoming.sync.lock().await;
    incoming
        .folder
        .rename(&path, &destination)
        .await
        .map_err(message)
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
    let hosted = desktop.published.lock().await.get(&id).cloned();
    let root = if let Some(share) = hosted {
        share.directory().to_owned()
    } else {
        desktop.incoming(&id).await?.folder.directory.clone()
    };
    async_runtime::spawn_blocking(move || {
        let directory = reveal_directory(&root, &path, folder)?;
        open::that_detached(directory).map_err(message)
    })
    .await
    .map_err(message)?
}

async fn local_file(desktop: &Desktop, id: &str, path: &str) -> Result<PathBuf, String> {
    let directory = desktop
        .published
        .lock()
        .await
        .get(id)
        .map(|share| share.directory().to_owned());
    if let Some(directory) = directory {
        let full = directory.join(path).canonicalize().map_err(message)?;
        let valid = full.strip_prefix(&directory).ok().is_some_and(|relative| {
            relative
                .components()
                .all(|part| !part.as_os_str().eq_ignore_ascii_case(".RustSync"))
        });
        if !valid || !full.is_file() {
            return Err("文件路径无效。".into());
        }
        Ok(full)
    } else {
        desktop
            .incoming(id)
            .await?
            .folder
            .local_path(path)
            .map_err(message)
    }
}

#[cfg(desktop)]
#[tauri::command]
async fn open_file(desktop: State<'_, Desktop>, id: String, path: String) -> Result<(), String> {
    let local = local_file(&desktop, &id, &path).await?;
    let hosted = desktop.published.lock().await.get(&id).cloned();
    if let Some(share) = hosted {
        share.touch(&path).map_err(message)?;
    } else {
        desktop
            .incoming(&id)
            .await?
            .folder
            .touch(&path)
            .map_err(message)?;
    }
    open::that_detached(local).map_err(message)
}

#[tauri::command]
async fn index_sizes(desktop: State<'_, Desktop>, id: String) -> Result<[u64; 2], String> {
    let published = desktop.published.lock().await;
    let directory = if let Some(share) = published.get(&id) {
        share.directory().to_owned()
    } else {
        drop(published);
        desktop.incoming(&id).await?.folder.directory.clone()
    };
    let state = directory.join(".RustSync");
    let metadata = fs::metadata(state.join("index.sqlite3")).map_or(0, |stat| stat.len());
    let previews = ["previews", "share-previews", "offline-previews"]
        .iter()
        .map(|subdir| {
            fs::read_dir(state.join(subdir))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter_map(|entry| entry.metadata().ok())
                .filter(|stat| stat.is_file())
                .map(|stat| stat.len())
                .sum::<u64>()
        })
        .sum();
    Ok([metadata, previews])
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
) -> Result<Option<PathBuf>, String> {
    async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_parent(&window)
            .set_title(if receiving {
                "选择接收文件的存放位置"
            } else {
                "选择同步文件夹"
            })
            .pick_folder()
    })
    .await
    .map_err(message)
}

#[tauri::command]
async fn start_share(
    desktop: State<'_, Desktop>,
    receiver: State<'_, Receiver>,
    directory: PathBuf,
    mode: SyncMode,
) -> Result<String, String> {
    let _guard = desktop.folder_changes.lock().await;
    let directory = desktop.sync_directory(&directory, false).await?;
    desktop.check_overlap(&directory)?;
    let folder = FolderReplica::open(&receiver, &directory).map_err(message)?;
    if let Some(index) = folder.index().map_err(message)? {
        let existing = receiver.folder_id(&index.peer).map_err(message)?;
        if desktop.received.lock().await.contains_key(&existing) {
            return Err("此同步文件夹已添加。".into());
        }
    }
    folder.set_sync_mode(mode).map_err(message)?;
    let pairing = folder.create_repository().await.map_err(message)?;
    let id = receiver.folder_id(&pairing).map_err(message)?;
    desktop.register_folder(id.clone(), folder, pairing).await?;
    Ok(id)
}

#[tauri::command]
async fn get_share_code(
    desktop: State<'_, Desktop>,
    id: String,
    kind: ShareCodeKind,
) -> Result<String, String> {
    {
        let published = desktop.published.lock().await;
        if let Some(share) = published.get(&id) {
            return share.share_code(kind).await.map_err(message);
        }
    }
    desktop
        .incoming(&id)
        .await?
        .folder
        .share_code(kind)
        .await
        .map_err(message)
}

#[tauri::command]
async fn stop_share(desktop: State<'_, Desktop>, id: String) -> Result<(), String> {
    let _guard = desktop.folder_changes.lock().await;
    let mut published = desktop.published.lock().await;
    if let Some(share) = published.get(&id) {
        desktop.save(|prefs| prefs.published.retain(|path| path != share.directory()))?;
        published.remove(&id);
    } else {
        desktop.save(|prefs| {
            prefs.received.remove(&id);
        })?;
        desktop.received.lock().await.remove(&id);
    }
    Ok(())
}

async fn restore(desktop: &Desktop, receiver: &Receiver, prefs: Preferences) {
    for directory in prefs.published {
        #[cfg(target_os = "android")]
        if !desktop
            .storage
            .can_restore(desktop.settings_path.parent().unwrap(), &directory)
            .await
        {
            continue;
        }
        match receiver.host_folder(&directory).await {
            Ok(share) => {
                desktop
                    .published
                    .lock()
                    .await
                    .insert(share.id(), Arc::new(share));
            }
            Err(error) => eprintln!("Restore {}: {error:#}", directory.display()),
        }
    }
    for (id, config) in prefs.received {
        #[cfg(target_os = "android")]
        if !desktop
            .storage
            .can_restore(desktop.settings_path.parent().unwrap(), &config.directory)
            .await
        {
            continue;
        }
        match FolderReplica::open(receiver, &config.directory) {
            Ok(folder) => {
                desktop
                    .received
                    .lock()
                    .await
                    .insert(id, Arc::new(Incoming::new(folder, config)));
            }
            Err(error) => eprintln!("Restore {}: {error:#}", config.directory.display()),
        }
    }
}

async fn run_scheduler(handle: tauri::AppHandle) {
    let desktop = handle.state::<Desktop>();
    let mut interval = tokio::time::interval(Duration::from_secs(3));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tasks = tokio::task::JoinSet::new();
    let mut scans = BTreeMap::new();
    loop {
        interval.tick().await;
        let shares: Vec<_> = desktop.published.lock().await.values().cloned().collect();
        for share in shares {
            let guard = scans
                .entry(share.id())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())));
            let Ok(guard) = guard.clone().try_lock_owned() else {
                continue;
            };
            tasks.spawn(async move {
                if let Err(error) = share.scan_directory(false).await {
                    eprintln!("Scan {}: {error:#}", share.directory().display());
                }
                if let Err(error) = share.expire().await {
                    eprintln!("Expire {}: {error:#}", share.directory().display());
                }
                drop(guard);
                if let Err(error) = share.update_images(false).await {
                    eprintln!("Index images {}: {error:#}", share.directory().display());
                }
            });
        }
        while tasks.try_join_next().is_some() {}
        for incoming in desktop.received.lock().await.values().cloned() {
            if incoming.sync.try_lock().is_ok() {
                tasks.spawn(async move {
                    if let Err(error) = incoming.sync(false).await {
                        eprintln!("Sync {}: {error}", incoming.folder.directory.display());
                    }
                });
            }
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(target_os = "android")]
    let builder = builder.plugin(android::storage::init());
    builder
        .manage(DirectFeed::default())
        .manage(SharedFeed::default())
        .setup(|app| {
            let state = match std::env::var_os("RUSTSYNC_STATE_DIR") {
                Some(path) => path.into(),
                None => app.path().app_local_data_dir()?,
            };
            let receiver = Receiver::open(&state)?;
            let settings_path = state.canonicalize()?.join("desktop.json");
            let prefs = match fs::File::open(&settings_path) {
                Ok(file) => serde_json::from_reader::<_, Preferences>(file)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Preferences::default()
                }
                Err(error) => return Err(error.into()),
            };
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
                published: Default::default(),
                received: Default::default(),
                folder_changes: Default::default(),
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
            device_id,
            watch_direct_peers,
            watch_shared_connections,
            network_settings,
            configure_listener,
            save_device,
            list_folders,
            transfer_status,
            invitation_mode,
            set_sync_mode,
            sync_folder,
            join_share,
            set_backup_deleted,
            preview_file,
            card_thumbnail,
            download_file,
            cancel_download,
            set_availability,
            refresh_index_only,
            storage_options,
            local_versions,
            verify_local_blocks,
            save_storage_options,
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
mod reveal_tests {
    use super::*;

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
