use std::{
    collections::BTreeMap,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use rustsync::StorageKind;
use rustsync::{
    Availability, FolderReplica, FolderSyncReport, IndexSnapshot, PeerNode, Receiver,
    ReplicaRegistration, ShareCodeKind, SharedConnection, StorageOptions, SyncMode,
    TransferSnapshot,
};
use serde::{Deserialize, Serialize};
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

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Preferences {
    #[cfg(windows)]
    cloud_roots: BTreeMap<String, PathBuf>,
    paused: std::collections::BTreeSet<String>,
    bind: SocketAddr,
    hosts: Vec<SocketAddr>,
    relay: bool,
    relay_kib: u32,
    name: String,
    #[serde(rename = "received")]
    repositories: BTreeMap<String, RepositoryConfig>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            #[cfg(windows)]
            cloud_roots: Default::default(),
            paused: Default::default(),
            bind: SocketAddr::from(([0, 0, 0, 0], 48222)),
            hosts: Vec::new(),
            name: std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .ok()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "RustSync".into()),
            relay: true,
            relay_kib: 0,
            repositories: BTreeMap::new(),
        }
    }
}

impl Preferences {
    fn retain_repositories(&mut self) {
        self.repositories.retain(|id, config| {
            Receiver::repository_id(&config.pairing).is_ok_and(|actual| actual == *id)
        });
        self.paused.retain(|id| self.repositories.contains_key(id));
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct RepositoryConfig {
    directory: PathBuf,
    pairing: String,
}

struct Repository {
    #[cfg(windows)]
    cloud: cloud::Service,
    config: RepositoryConfig,
    folder: FolderReplica,
    sync: async_runtime::Mutex<()>,
    policy_changes: async_runtime::Mutex<()>,
    registration: Mutex<Option<ReplicaRegistration>>,
}

impl Repository {
    fn new(folder: FolderReplica, config: RepositoryConfig) -> Self {
        Self::with_pause(folder, config, false)
    }

    fn with_pause(folder: FolderReplica, config: RepositoryConfig, paused: bool) -> Self {
        let registration = Mutex::new((!paused).then(|| folder.serve()));
        Self {
            #[cfg(windows)]
            cloud: Default::default(),
            config,
            folder,
            sync: async_runtime::Mutex::new(()),
            policy_changes: async_runtime::Mutex::new(()),
            registration,
        }
    }

    fn paused(&self) -> bool {
        self.registration.lock().unwrap().is_none()
    }

    fn require_running(&self) -> Result<(), String> {
        if self.paused() {
            return Err("此仓库已暂停，请先恢复同步".into());
        }
        Ok(())
    }

    async fn mutation_guard(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, String> {
        let guard = self.sync.lock().await;
        self.require_running()?;
        if self.folder.pending_storage().map_err(message)?.is_some() {
            return Err("请在设置中继续上一次存储重建".into());
        }
        Ok(guard)
    }

    async fn sync(&self, force: bool) -> Result<FolderSyncReport, String> {
        let _guard = self.sync.lock().await;
        #[cfg(windows)]
        let _projection = self.cloud.gate.lock().await;
        self.require_running()?;
        let backup_deleted = self.folder.backup_deleted().map_err(message)?;
        // Keep the large sync future off the Tauri command and scheduler stacks.
        Box::pin(
            self.folder
                .sync(&self.config.pairing, backup_deleted, force),
        )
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
    repositories: async_runtime::Mutex<BTreeMap<String, Arc<Repository>>>,
    folder_changes: async_runtime::Mutex<()>,
    startup: tokio::sync::watch::Sender<Option<Vec<String>>>,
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
        #[cfg(windows)]
        if config
            .cloud_roots
            .values()
            .any(|root| cloud::overlap(root, directory))
        {
            return Err("目录不能与资源管理器按需浏览目录重叠。".into());
        }
        if config
            .repositories
            .values()
            .map(|entry| &entry.directory)
            .any(|other| directory.starts_with(other) || other.starts_with(directory))
        {
            return Err("同步目录不能重叠，请选择其他目录。".into());
        }
        if self.settings_path.starts_with(directory) {
            return Err("同步目录不能包含应用数据目录。".into());
        }
        Ok(())
    }

    async fn repository(&self, id: &str) -> Result<Arc<Repository>, String> {
        self.repositories
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| "同步文件夹已停止。".into())
    }

    async fn register_folder(
        &self,
        id: String,
        folder: FolderReplica,
        pairing: String,
    ) -> Result<(), String> {
        let config = RepositoryConfig {
            directory: folder.directory.clone(),
            pairing,
        };
        self.save(|prefs| {
            prefs.repositories.insert(id.clone(), config.clone());
        })?;
        self.repositories
            .lock()
            .await
            .insert(id, Arc::new(Repository::new(folder, config)));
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
struct RepositoryInfo {
    #[cfg(windows)]
    view_deletes: BTreeMap<String, String>,
    #[cfg(windows)]
    view_error: Option<String>,
    id: String,
    directory: PathBuf,
    backup_deleted: bool,
    sync_mode: SyncMode,
    paused: bool,
    index: IndexSnapshot,
}

#[tauri::command]
async fn list_folders(desktop: State<'_, Desktop>) -> Result<Vec<RepositoryInfo>, String> {
    let repositories = desktop.repositories.lock().await.clone();
    let result = async_runtime::spawn_blocking(move || -> Result<_, String> {
        let mut result = Vec::with_capacity(repositories.len());
        for (id, repo) in repositories {
            if let Some(index) = repo.folder.index().map_err(message)? {
                result.push(RepositoryInfo {
                    #[cfg(windows)]
                    view_deletes: repo.folder.view_deletes().map_err(message)?,
                    #[cfg(windows)]
                    view_error: repo.cloud.status.lock().unwrap().1.clone(),
                    id,
                    directory: repo.config.directory.clone(),
                    backup_deleted: repo.folder.backup_deleted().map_err(message)?,
                    sync_mode: repo.folder.sync_mode().map_err(message)?,
                    paused: repo.paused(),
                    index,
                });
            }
        }
        Ok(result)
    })
    .await
    .map_err(message)??;
    Ok(result)
}

#[tauri::command]
async fn set_sync_paused(
    desktop: State<'_, Desktop>,
    id: String,
    paused: bool,
) -> Result<(), String> {
    change_pause(&desktop, &id, paused).await
}

async fn change_pause(desktop: &Desktop, id: &str, paused: bool) -> Result<(), String> {
    let _change = desktop.folder_changes.lock().await;
    let repo = desktop.repository(id).await?;
    let _sync = repo.sync.lock().await;
    let _policy = repo.policy_changes.lock().await;
    #[cfg(windows)]
    let gate = repo.cloud.gate.lock().await;
    if repo.paused() == paused {
        return Ok(());
    }
    desktop.save(|prefs| {
        if paused {
            prefs.paused.insert(id.to_owned());
        } else {
            prefs.paused.remove(id);
        }
    })?;
    // Dropping the registration also removes inbound service and presence
    // for this repository. Keep the Explorer registration and all local data.
    *repo.registration.lock().unwrap() = (!paused).then(|| repo.folder.serve());
    #[cfg(windows)]
    {
        drop(gate);
        drop(_policy);
        if !paused {
            cloud::resume(&repo);
        }
    }
    Ok(())
}

#[tauri::command]
async fn sync_folder(desktop: State<'_, Desktop>, id: String) -> Result<FolderSyncReport, String> {
    desktop.repository(&id).await?.sync(true).await
}

#[tauri::command]
async fn join_share(
    desktop: State<'_, Desktop>,
    receiver: State<'_, Receiver>,
    pairing: String,
    directory: PathBuf,
    mode: SyncMode,
    storage: Option<StorageKind>,
    mount: Option<PathBuf>,
) -> Result<(), String> {
    let _guard = desktop.folder_changes.lock().await;
    let id = Receiver::repository_invitation_id(&pairing).map_err(message)?;
    let directory = desktop.sync_directory(&directory, true).await?;
    if desktop.repositories.lock().await.contains_key(&id) {
        return Err("此共享文件夹已添加。".into());
    }
    desktop.check_overlap(&directory)?;
    validate_mount(&desktop, &directory, storage, mount.as_deref())?;
    let folder = FolderReplica::open(&receiver, &directory).map_err(message)?;
    if folder.repository_pairing().map_err(message)?.is_none() {
        folder.initialize_files().map_err(message)?;
    }
    let pairing = Box::pin(folder.join_repository(&pairing))
        .await
        .map_err(message)?;
    folder.set_sync_mode(mode).map_err(message)?;
    desktop.register_folder(id.clone(), folder, pairing).await?;
    finish_creation(&desktop, &id, storage, mount).await
}

#[tauri::command]
async fn set_backup_deleted(
    desktop: State<'_, Desktop>,
    id: String,
    enabled: bool,
) -> Result<(), String> {
    let repository = desktop.repository(&id).await?;
    repository
        .folder
        .set_backup_deleted(enabled)
        .map_err(message)
}

#[tauri::command]
async fn set_sync_mode(
    desktop: State<'_, Desktop>,
    id: String,
    mode: SyncMode,
) -> Result<(), String> {
    let repository = desktop.repository(&id).await?;
    let _guard = repository.sync.lock().await;
    repository.folder.set_sync_mode(mode).map_err(message)
}

async fn cached_preview(desktop: &Desktop, id: &str, path: &str) -> Result<Response, String> {
    let data = desktop.repository(id).await?.folder.offline_preview(path);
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
async fn preview_text(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
) -> Result<preview::Text, String> {
    let repo = desktop.repository(&id).await?;
    async_runtime::spawn_blocking(move || {
        let local = repo.folder.local_path(&path).map_err(message)?;
        preview::text(fs::File::open(local).map_err(message)?)
    })
    .await
    .map_err(message)?
}

#[tauri::command]
async fn preview_wav(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
) -> Result<Response, String> {
    let repo = desktop.repository(&id).await?;
    async_runtime::spawn_blocking(move || {
        let local = repo.folder.local_path(&path).map_err(message)?;
        let bytes = preview::wav(fs::File::open(local).map_err(message)?).map_err(message)?;
        Ok(Response::new(bytes))
    })
    .await
    .map_err(message)?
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
    Ok(desktop
        .repository(&id)
        .await?
        .folder
        .cancel_download(&path, queued))
}

#[tauri::command]
async fn download_file(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    inherit: Option<bool>,
) -> Result<u64, String> {
    let repo = desktop.repository(&id).await?;
    repo.require_running()?;
    Box::pin(
        repo.folder
            .download_for_user(&path, !inherit.unwrap_or(false)),
    )
    .await
    .map_err(message)
}

#[tauri::command]
async fn pin_paths(
    desktop: State<'_, Desktop>,
    id: String,
    paths: Vec<String>,
) -> Result<(), String> {
    let repo = desktop.repository(&id).await?;
    let _policy = repo.policy_changes.lock().await;
    repo.require_running()?;
    let repository = repo.clone();
    async_runtime::spawn_blocking(move || repository.folder.pin_paths(paths).map_err(message))
        .await
        .map_err(message)?
}

#[tauri::command]
async fn set_availability(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    availability: Availability,
    defer_downloads: Option<bool>,
) -> Result<(), String> {
    let repo = desktop.repository(&id).await?;
    let _policy = repo.policy_changes.lock().await;
    repo.require_running()?;
    let prefix = format!("{path}/");
    if availability != Availability::Online {
        repo.folder
            .set_policy(&path, availability)
            .map_err(message)?;
    }
    let files = repo
        .folder
        .index()
        .map_err(message)?
        .map_or_else(Vec::new, |index| index.files);
    let mut error = None;
    for file in files
        .into_iter()
        .filter(|file| path.is_empty() || file.path == path || file.path.starts_with(&prefix))
    {
        if file.local == (availability != Availability::Online) {
            if file.local {
                let result = repo.folder.touch(&file.path);
                if let Err(failure) = result {
                    error = Some(message(failure));
                }
            }
            continue;
        }
        if defer_downloads.unwrap_or(false) && availability != Availability::Online {
            repo.folder.defer_download(&file.path);
            continue;
        }
        // An inline transfer future would enlarge the Tauri command even
        // when unpinning a local file skips both transfer branches.
        let result = match availability {
            Availability::Online => Box::pin(repo.folder.release(&file.path)).await,
            _ => Box::pin(repo.folder.download(&file.path)).await,
        };
        if let Err(failure) = result {
            error = Some(message(failure));
        }
    }
    error.map_or(Ok(()), Err)?;
    // A failed release must not schedule a delayed removal on the next reconnect.
    if availability == Availability::Online {
        repo.folder
            .set_policy(&path, availability)
            .map_err(message)?;
    }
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

async fn repository_directory(desktop: &Desktop, id: &str) -> Result<PathBuf, String> {
    Ok(desktop.repository(id).await?.folder.directory.clone())
}

#[tauri::command]
async fn verify_local_blocks(
    desktop: State<'_, Desktop>,
    id: String,
) -> Result<rustsync::blocks::IntegrityReport, String> {
    let directory = repository_directory(&desktop, &id).await?;
    async_runtime::spawn_blocking(move || rustsync::blocks::verify(&directory).map_err(message))
        .await
        .map_err(message)?
}

#[tauri::command]
async fn local_snapshots(
    desktop: State<'_, Desktop>,
    id: String,
    trash: bool,
    before: Option<i64>,
) -> Result<rustsync::snapshots::Page, String> {
    let directory = repository_directory(&desktop, &id).await?;
    async_runtime::spawn_blocking(move || {
        rustsync::snapshots::list(&directory, trash, before).map_err(message)
    })
    .await
    .map_err(message)?
}

// Retain only one report. A stale page request must never return paths
// belonging to a newer comparison or a different repository.
#[derive(Default)]
struct ComparisonCache {
    generation: u64,
    current: Option<(String, rustsync::snapshots::Comparison)>,
}

#[derive(Serialize)]
struct ComparisonResult {
    generation: u64,
    page: rustsync::snapshots::ComparisonPage,
}

#[tauri::command]
async fn compare_snapshots(
    desktop: State<'_, Desktop>,
    cache: State<'_, async_runtime::Mutex<ComparisonCache>>,
    id: String,
    base: i64,
    target: Option<i64>,
) -> Result<ComparisonResult, String> {
    let directory = repository_directory(&desktop, &id).await?;
    let mut cache = cache
        .try_lock()
        .map_err(|_| "另一项快照比较正在进行，请稍后重试")?;
    cache.current = None;
    let report = async_runtime::spawn_blocking(move || {
        rustsync::snapshots::compare(&directory, base, target).map_err(message)
    })
    .await
    .map_err(message)??;
    let page = report.page(0).map_err(message)?;
    cache.generation += 1;
    if page.more {
        cache.current = Some((id, report));
    }
    Ok(ComparisonResult {
        generation: cache.generation,
        page,
    })
}

#[tauri::command]
async fn comparison_page(
    desktop: State<'_, Desktop>,
    cache: State<'_, async_runtime::Mutex<ComparisonCache>>,
    id: String,
    generation: u64,
    offset: Option<usize>,
) -> Result<Option<rustsync::snapshots::ComparisonPage>, String> {
    if offset.is_some() {
        desktop.repository(&id).await?;
    }
    let mut cache = cache.lock().await;
    if generation != cache.generation || cache.current.as_ref().is_none_or(|(repo, _)| repo != &id)
    {
        return if offset.is_none() {
            Ok(None)
        } else {
            Err("比较结果已失效，请重新比较".into())
        };
    }
    if let Some(offset) = offset {
        let (_, report) = cache.current.as_ref().ok_or("请重新比较")?;
        report.page(offset).map(Some).map_err(message)
    } else {
        cache.current = None;
        Ok(None)
    }
}

#[tauri::command]
async fn snapshot_entries(
    desktop: State<'_, Desktop>,
    id: String,
    snapshot: i64,
    after: Option<String>,
) -> Result<Vec<rustsync::snapshots::Entry>, String> {
    let directory = repository_directory(&desktop, &id).await?;
    async_runtime::spawn_blocking(move || {
        rustsync::snapshots::entries(&directory, snapshot, after.as_deref()).map_err(message)
    })
    .await
    .map_err(message)?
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

#[tauri::command]
async fn change_snapshot(
    desktop: State<'_, Desktop>,
    id: String,
    action: String,
    snapshot: Option<i64>,
    selection: Option<String>,
) -> Result<String, String> {
    let repo = desktop.repository(&id).await?;
    let _sync = repo.mutation_guard().await?;
    #[cfg(windows)]
    let _projection = repo.cloud.gate.lock().await;
    let directory = repo.config.directory.clone();
    async_runtime::spawn_blocking(move || {
        use rustsync::snapshots;
        match action.as_str() {
            "create" => snapshots::create(&directory)
                .map(|id| format!("已创建本机快照 #{id}"))
                .map_err(message),
            "recover" => snapshots::recover_selection(
                &directory,
                snapshot.ok_or("请选择要恢复的记录")?,
                selection.as_deref(),
            )
            .map(|path| format!("已恢复到 {path}，下次同步时将作为新文件提交。"))
            .map_err(message),
            "rescue" => snapshots::rescue(&directory, snapshot.ok_or("请选择暂存记录")?)
                .map(|saved| format!("已核验暂存文件，内容保存在回收站 #{saved}。"))
                .map_err(message),
            "remove" => snapshots::remove(&directory, snapshot.ok_or("请选择要删除的记录")?)
                .map(|()| "已永久删除本机记录。".to_owned())
                .map_err(message),
            _ => Err("未知快照操作".to_string()),
        }
    })
    .await
    .map_err(message)?
}

#[tauri::command]
async fn version_timeline(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    anchor: Option<i64>,
) -> Result<Vec<rustsync::blocks::Version>, String> {
    let dir = repository_directory(&desktop, &id).await?;
    async_runtime::spawn_blocking(move || {
        rustsync::blocks::timeline(&dir, &path, anchor).map_err(message)
    })
    .await
    .map_err(message)?
}

#[tauri::command]
async fn version_document(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    version: i64,
    working: bool,
) -> Result<rustsync::blocks::Document, String> {
    let dir = repository_directory(&desktop, &id).await?;
    async_runtime::spawn_blocking(move || {
        rustsync::blocks::document(&dir, &path, version, working).map_err(message)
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

#[derive(Serialize)]
#[serde(untagged)]
enum LocalVersions {
    All(rustsync::blocks::BlockStats),
    File(rustsync::blocks::FileHistory),
    Copy(String),
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn local_versions(
    desktop: State<'_, Desktop>,
    id: String,
    action: String,
    version: Option<i64>,
    before: Option<i64>,
    path: Option<String>,
    expected: Option<String>,
    head: Option<i64>,
) -> Result<LocalVersions, String> {
    let repo = desktop.repository(&id).await?;
    let _sync = repo.mutation_guard().await?;
    #[cfg(windows)]
    let _projection = repo.cloud.gate.lock().await;
    let directory = repo.config.directory.clone();
    let repository = repo.clone();
    async_runtime::spawn_blocking(move || {
        match action.as_str() {
            "list" => {}
            "restore" => repository
                .folder
                .restore_version_at(
                    version.ok_or("缺少版本")?,
                    expected.as_deref().ok_or("缺少目标文件")?,
                    head,
                )
                .map_err(message)?,
            "copy" => {
                return rustsync::blocks::recover_copy(&directory, version.ok_or("缺少版本")?)
                    .map(LocalVersions::Copy)
                    .map_err(message);
            }
            "remove" => rustsync::blocks::remove_history(&directory, version.ok_or("缺少版本")?)
                .map_err(message)?,
            _ => return Err("未知操作".to_string()),
        }
        match path {
            Some(path) => rustsync::blocks::file_history_page(&directory, &path, before)
                .map(LocalVersions::File)
                .map_err(message),
            None => rustsync::blocks::history_page(&directory, before)
                .map(LocalVersions::All)
                .map_err(message),
        }
    })
    .await
    .map_err(message)?
}

fn validate_mount(
    _desktop: &Desktop,
    _directory: &Path,
    storage: Option<StorageKind>,
    _mount: Option<&Path>,
) -> Result<(), String> {
    if storage == Some(StorageKind::Blocks) {
        #[cfg(windows)]
        cloud::validate_root(
            _desktop,
            &_mount
                .ok_or("请选择独立空目录用于挂载")?
                .canonicalize()
                .map_err(message)?,
            _directory,
        )?;
        #[cfg(not(windows))]
        return Err("此设备不支持 Windows 挂载目录".into());
    }
    Ok(())
}

async fn finish_creation(
    desktop: &Desktop,
    id: &str,
    storage: Option<StorageKind>,
    _mount: Option<PathBuf>,
) -> Result<(), String> {
    let repo = desktop.repository(id).await?;
    repo.folder.enable_file_history().map_err(message)?;
    let current = repo.folder.storage_kind().map_err(message)?;
    if current == Some(StorageKind::Blocks) && storage != current {
        return Err("该目录已有分块仓库，请到仓库设置中重新挂载".into());
    }
    #[cfg(windows)]
    if storage == Some(StorageKind::Blocks) {
        cloud::switch(desktop, id, StorageKind::Blocks, _mount)
            .await
            .map_err(|e| format!("仓库已添加，分块存储尚未就绪。请在仓库设置中重试。{e}"))?;
    } else {
        // Registration errors are reported by the Explorer status row.
        // File sync remains usable on volumes without Cloud Files support.
        let _ = cloud::restore_root(&repo, None).await;
    }
    Ok(())
}

#[derive(Serialize)]
struct StorageSettings {
    #[serde(flatten)]
    options: StorageOptions,
    kind: Option<StorageKind>,
    rebuilding: Option<StorageKind>,
    supports_blocks: bool,
}
#[tauri::command]
async fn storage_options(
    desktop: State<'_, Desktop>,
    id: String,
) -> Result<StorageSettings, String> {
    let repo = desktop.repository(&id).await?;
    Ok(StorageSettings {
        options: repo.folder.storage_options().map_err(message)?,
        kind: repo.folder.storage_kind().map_err(message)?,
        rebuilding: repo.folder.pending_storage().map_err(message)?,
        supports_blocks: cfg!(windows),
    })
}

#[tauri::command]
async fn rebuild_storage(
    desktop: State<'_, Desktop>,
    id: String,
    target: StorageKind,
    mount: Option<PathBuf>,
    confirmed: bool,
) -> Result<(), String> {
    if !confirmed {
        return Err("需要确认耗时的存储重建操作".into());
    }
    let _guard = desktop.folder_changes.lock().await;
    #[cfg(windows)]
    {
        cloud::switch(&desktop, &id, target, mount).await
    }
    #[cfg(not(windows))]
    {
        let _ = (id, target, mount);
        Err("此设备不支持更改挂载类型".into())
    }
}

#[tauri::command]
async fn save_storage_options(
    desktop: State<'_, Desktop>,
    id: String,
    options: StorageOptions,
) -> Result<(), String> {
    let repo = desktop.repository(&id).await?;
    let _guard = repo.policy_changes.lock().await;
    let repository = repo.clone();
    if repository
        .folder
        .storage_options()
        .map_err(message)?
        .block_store
        != options.block_store
    {
        return Err("请通过存储类型切换并确认重建".into());
    }
    async_runtime::spawn_blocking(move || repository.folder.set_storage_options(options))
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
    let repo = desktop.repository(&id).await?;
    let _sync = repo.mutation_guard().await?;
    #[cfg(windows)]
    let _projection = repo.cloud.gate.lock().await;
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
    let repository = desktop.repository(&id).await?;
    let _sync = repository.mutation_guard().await?;
    #[cfg(windows)]
    let _projection = repository.cloud.gate.lock().await;
    repository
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

async fn local_file(desktop: &Desktop, id: &str, path: &str) -> Result<PathBuf, String> {
    #[cfg(windows)]
    if let Some(root) = cloud::mounted(desktop.repository(id).await?.as_ref())? {
        if path.split('/').any(|p| {
            matches!(p, "" | "." | "..")
                || p.contains([':', '\\'])
                || p.eq_ignore_ascii_case(".RustSync")
        }) {
            return Err("文件路径无效".into());
        }
        let local = root.join(path);
        if local.canonicalize().map_err(message)? != local || !local.is_file() {
            return Err("文件尚未挂载，请刷新后重试".into());
        }
        return Ok(local);
    }
    desktop
        .repository(id)
        .await?
        .folder
        .local_path(path)
        .map_err(message)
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

#[tauri::command]
async fn index_sizes(desktop: State<'_, Desktop>, id: String) -> Result<[u64; 2], String> {
    let directory = repository_directory(&desktop, &id).await?;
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

#[tauri::command]
async fn start_share(
    desktop: State<'_, Desktop>,
    receiver: State<'_, Receiver>,
    directory: PathBuf,
    mode: SyncMode,
    storage: Option<StorageKind>,
    mount: Option<PathBuf>,
) -> Result<String, String> {
    let _guard = desktop.folder_changes.lock().await;
    let directory = desktop.sync_directory(&directory, false).await?;
    desktop.check_overlap(&directory)?;
    validate_mount(&desktop, &directory, storage, mount.as_deref())?;
    let folder = FolderReplica::open(&receiver, &directory).map_err(message)?;
    if folder.repository_pairing().map_err(message)?.is_none() {
        folder.initialize_files().map_err(message)?;
    }
    if let Some(pairing) = folder.repository_pairing().map_err(message)? {
        let existing = Receiver::repository_id(&pairing).map_err(message)?;
        if desktop.repositories.lock().await.contains_key(&existing) {
            return Err("此同步文件夹已添加。".into());
        }
    }
    folder.set_sync_mode(mode).map_err(message)?;
    let pairing = Box::pin(folder.create_repository())
        .await
        .map_err(message)?;
    let id = Receiver::repository_id(&pairing).map_err(message)?;
    desktop.register_folder(id.clone(), folder, pairing).await?;
    finish_creation(&desktop, &id, storage, mount).await?;
    Ok(id)
}

#[tauri::command]
async fn get_share_code(
    desktop: State<'_, Desktop>,
    id: String,
    kind: ShareCodeKind,
) -> Result<String, String> {
    desktop
        .repository(&id)
        .await?
        .folder
        .share_code(kind)
        .await
        .map_err(message)
}

#[tauri::command]
async fn stop_share(desktop: State<'_, Desktop>, id: String) -> Result<(), String> {
    let _guard = desktop.folder_changes.lock().await;
    #[cfg(windows)]
    cloud::stop(&desktop, &id).await?;
    desktop.save(|prefs| {
        prefs.repositories.remove(&id);
        prefs.paused.remove(&id);
    })?;
    desktop.repositories.lock().await.remove(&id);
    Ok(())
}

// The webview may subscribe before or after the native startup scan. Keep
// the completed report available even when no webview was listening.
async fn startup_report(
    mut report: tokio::sync::watch::Receiver<Option<Vec<String>>>,
) -> Result<Vec<String>, String> {
    let ready = report.wait_for(Option::is_some).await.map_err(message)?;
    Ok(ready.clone().unwrap_or_default())
}

#[tauri::command]
async fn startup_issues(desktop: State<'_, Desktop>) -> Result<Vec<String>, String> {
    startup_report(desktop.startup.subscribe()).await
}

async fn restore(desktop: &Desktop, receiver: &Receiver, prefs: Preferences) {
    let mut issues = Vec::new();
    for (id, config) in prefs.repositories {
        #[cfg(target_os = "android")]
        if !desktop
            .storage
            .can_restore(desktop.settings_path.parent().unwrap(), &config.directory)
            .await
        {
            issues.push(format!(
                "无法访问「{}」，请检查手机文件夹权限。",
                config.directory.display()
            ));
            continue;
        }
        match FolderReplica::open(receiver, &config.directory).and_then(|folder| {
            if folder.repository_pairing()?.as_deref() != Some(&config.pairing) {
                return Err(std::io::Error::other("本机仓库与设置不匹配").into());
            }
            folder.enable_file_history()?;
            Ok(folder)
        }) {
            Ok(folder) => {
                let repo = Arc::new(Repository::with_pause(
                    folder,
                    config,
                    prefs.paused.contains(&id),
                ));
                #[cfg(windows)]
                if let Err(error) =
                    cloud::restore_root(&repo, prefs.cloud_roots.get(&id).cloned()).await
                {
                    issues.push(format!(
                        "「{}」云文件连接失败，普通文件同步仍可使用：{error}",
                        repo.folder.directory.display()
                    ));
                }
                desktop.repositories.lock().await.insert(id, repo);
            }
            Err(error) => issues.push(format!("「{}」\n{error:#}", config.directory.display())),
        }
    }
    desktop.startup.send_replace(Some(issues));
}

async fn run_scheduler(handle: tauri::AppHandle) {
    let desktop = handle.state::<Desktop>();
    let mut interval = tokio::time::interval(Duration::from_secs(3));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        interval.tick().await;
        while tasks.try_join_next().is_some() {}
        for repository in desktop.repositories.lock().await.values().cloned() {
            if repository.paused() {
                continue;
            }
            #[cfg(windows)]
            cloud::schedule(&repository);
            if repository.sync.try_lock().is_ok() {
                tasks.spawn(async move {
                    if let Err(error) = repository.sync(false).await {
                        eprintln!("Sync {}: {error}", repository.folder.directory.display());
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
