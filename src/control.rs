// Shared repository management, commands and scheduling for Tauri and the Linux daemon.
use std::{
    collections::BTreeMap,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use rustsync::StorageKind;
use rustsync::services;
use rustsync::{
    Availability, FolderReplica, FolderSyncReport, IndexSnapshot, PeerNode, Receiver,
    ReplicaRegistration, ShareCodeKind, StorageOptions, SyncMode, TransferSnapshot,
};
use serde::{Deserialize, Serialize};
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Preferences {
    plugins: rustsync::plugins::Registry,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    services: BTreeMap<String, services::Settings>,
    #[serde(rename = "webdav", skip_serializing)]
    legacy_webdav: BTreeMap<String, serde_json::Value>,
    #[cfg(not(any(desktop, mobile)))]
    location: Option<storage::Settings>,
    #[cfg(windows)]
    cloud_roots: BTreeMap<String, PathBuf>,
    #[cfg(windows)]
    hidden_roots: std::collections::BTreeSet<String>,
    #[cfg(windows)]
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    mount_cleanup: std::collections::BTreeSet<String>,
    paused: std::collections::BTreeSet<String>,
    bind: SocketAddr,
    hosts: Vec<SocketAddr>,
    relay: bool,
    relay_kib: u32,
    name: String,
    #[serde(rename = "received")]
    repositories: BTreeMap<String, RepositoryConfig>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<String, PendingJoin>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    removals: BTreeMap<String, PendingRemoval>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            plugins: Default::default(),
            services: Default::default(),
            legacy_webdav: Default::default(),
            #[cfg(windows)]
            cloud_roots: Default::default(),
            #[cfg(windows)]
            hidden_roots: Default::default(),
            #[cfg(windows)]
            mount_cleanup: Default::default(),
            #[cfg(not(any(desktop, mobile)))]
            location: None,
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
            pending: BTreeMap::new(),
            removals: BTreeMap::new(),
        }
    }
}

impl Preferences {
    fn active_services(&self, id: &str) -> Option<services::Settings> {
        let mut settings = self.services.get(id)?.clone();
        settings.retain(|plugin, _| self.plugins.effective(plugin, id));
        Some(settings)
    }

    fn unregister(&mut self, id: &str) {
        self.repositories.remove(id);
        #[cfg(windows)]
        {
            self.hidden_roots.remove(id);
            self.cloud_roots.remove(id);
            self.mount_cleanup.remove(id);
        }
        self.services.remove(id);
        self.plugins.overrides.remove(id);
        self.paused.remove(id);
    }

    fn retain_repositories(&mut self) {
        self.repositories.retain(|id, config| {
            Receiver::repository_id(&config.pairing).is_ok_and(|actual| actual == *id)
        });
        self.pending.retain(|id, join| {
            !self.repositories.contains_key(id)
                && Receiver::saved_invitation_id(&join.invitation).is_ok_and(|actual| actual == *id)
        });
        #[cfg(windows)]
        self.mount_cleanup
            .retain(|id| self.repositories.contains_key(id) && self.cloud_roots.contains_key(id));
        #[cfg(windows)]
        self.hidden_roots
            .retain(|id| self.repositories.contains_key(id));
        self.paused
            .retain(|id| self.repositories.contains_key(id) || self.pending.contains_key(id));
        for (id, config) in std::mem::take(&mut self.legacy_webdav) {
            self.services
                .entry(id)
                .or_default()
                .entry("org.rustsync.webdav".into())
                .or_insert(config);
        }
        self.services
            .retain(|id, _| self.repositories.contains_key(id));
        self.plugins.migrate_bundled();
        self.plugins
            .overrides
            .retain(|id, _| self.repositories.contains_key(id));
        if self.plugins.migrated_services {
            return;
        }
        self.plugins.migrated_services = true;
        for id in self.services.values().flat_map(|settings| settings.keys()) {
            if !self.plugins.disabled.contains(id) {
                self.plugins.enabled_builtins.insert(id.clone());
            }
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct RepositoryConfig {
    #[cfg(not(any(desktop, mobile)))]
    volume: storage::Volume,
    directory: PathBuf,
    pairing: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct PendingRemoval {
    config: RepositoryConfig,
    slot: PathBuf,
    committed: bool,
}

impl PendingRemoval {
    fn resolve(&self) -> Result<(), String> {
        #[cfg(not(any(desktop, mobile)))]
        self.config
            .volume
            .verify_directory(&self.config.directory)?;
        FolderReplica::finish_removal(
            &self.config.directory,
            &self.slot,
            &self.config.pairing,
            self.committed,
        )
        .map_err(|e| format!("删除恢复未完成，请保留 {} · {e:#}", self.slot.display()))
    }
}

// A signed invitation identifies a repository, but is not a membership.
// Only promote it to "received" after redemption and the first verified index.
#[derive(Clone, Serialize, Deserialize)]
struct PendingJoin {
    #[cfg(not(any(desktop, mobile)))]
    volume: storage::Volume,
    directory: PathBuf,
    invitation: String,
    mode: SyncMode,
    storage: Option<StorageKind>,
    #[serde(skip)]
    progress: Arc<Mutex<JoinProgress>>,
}

#[derive(Default)]
struct JoinProgress {
    task: Option<tokio::task::JoinHandle<JoinResult>>,
    backoff: rustsync::SyncBackoff,
    error: Option<String>,
    rejected: bool,
}

type JoinResult = Result<(FolderReplica, String), JoinFailure>;
enum JoinFailure {
    Offline,
    Rejected,
    Expired,
    Local(String),
}

impl Drop for JoinProgress {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl PendingJoin {
    async fn cancel(&self) {
        let task = self.progress.lock().unwrap().task.take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

async fn attempt_join(
    receiver: Receiver,
    directory: PathBuf,
    invitation: String,
    mode: SyncMode,
) -> JoinResult {
    let local = |e| JoinFailure::Local(message(e));
    if directory.canonicalize().as_ref().ok() != Some(&directory) {
        return Err(JoinFailure::Local(
            "无法访问接收目录，请检查路径和权限".into(),
        ));
    }
    let folder = FolderReplica::open_async(&receiver, &directory)
        .await
        .map_err(local)?;
    let pairing = match folder.repository_pairing().map_err(local)? {
        // Recover a crash between installation and committing the preferences.
        Some(current) => {
            if Receiver::repository_id(&current).map_err(local)?
                != Receiver::saved_invitation_id(&invitation).map_err(local)?
            {
                return Err(JoinFailure::Local("此目录已加入其他仓库".into()));
            }
            current
        }
        None => Box::pin(folder.join_repository(&invitation))
            .await
            .map_err(|error| {
                if error.is::<rustsync::InvitationExpired>() {
                    JoinFailure::Expired
                } else if error.is::<rustsync::InvitationRejected>() {
                    JoinFailure::Rejected
                } else {
                    JoinFailure::Offline
                }
            })?,
    };
    folder.set_sync_mode(mode).map_err(local)?;
    Ok((folder, pairing))
}

// Session-only observations. A local scan (including a successful one)
// cannot establish that another device has exchanged an index with us.
#[derive(Clone, Serialize)]
struct SyncOutcome {
    peers: Option<rustsync::PeerSync>,
    #[cfg(not(any(desktop, mobile)))]
    finished_at: String,
    last_exchange_ms: Option<u64>,
    error: Option<String>,
}

struct Repository {
    services: Mutex<services::Services<Repository>>,
    #[cfg(any(windows, target_os = "linux", target_os = "android"))]
    changes: Mutex<working_tree::Changes>,
    #[cfg(windows)]
    cloud: cloud::Service,
    config: RepositoryConfig,
    folder: FolderReplica,
    sync: async_runtime::Mutex<()>,
    policy_changes: async_runtime::Mutex<()>,
    #[cfg(all(feature = "media-library", any(desktop, mobile)))]
    library_writes: Arc<tokio::sync::Mutex<()>>,
    registration: Mutex<Option<ReplicaRegistration>>,
    backoff: Mutex<rustsync::SyncBackoff>,
    last_run: Mutex<Option<SyncOutcome>>,
}

impl Repository {
    fn new(folder: FolderReplica, config: RepositoryConfig) -> Self {
        Self::with_pause(folder, config, false)
    }

    fn with_pause(folder: FolderReplica, config: RepositoryConfig, paused: bool) -> Self {
        let registration = Mutex::new((!paused).then(|| folder.serve()));
        Self {
            services: Mutex::default(),
            #[cfg(any(windows, target_os = "linux", target_os = "android"))]
            changes: Mutex::default(),
            #[cfg(windows)]
            cloud: Default::default(),
            config,
            folder,
            sync: async_runtime::Mutex::new(()),
            policy_changes: async_runtime::Mutex::new(()),
            #[cfg(all(feature = "media-library", any(desktop, mobile)))]
            library_writes: Default::default(),
            registration,
            backoff: Mutex::default(),
            last_run: Mutex::default(),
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
        let result = self.run_sync(force).await;
        self.backoff.lock().unwrap().record(result.as_ref().ok());
        let peers = result.as_ref().ok().map(|report| report.peers);
        let mut last = self.last_run.lock().unwrap();
        let last_exchange_ms = if peers.is_some_and(|p| p.succeeded > 0) {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|t| t.as_millis() as u64)
        } else {
            last.as_ref().and_then(|run| run.last_exchange_ms)
        };
        *last = Some(SyncOutcome {
            peers,
            #[cfg(not(any(desktop, mobile)))]
            finished_at: chrono::Utc::now().to_rfc3339(),
            last_exchange_ms,
            error: result.as_ref().err().cloned(),
        });
        result
    }

    async fn run_sync(&self, force: bool) -> Result<FolderSyncReport, String> {
        #[cfg(not(any(desktop, mobile)))]
        self.config.volume.verify(&self.folder.directory, true)?;
        let backup_deleted = self.folder.backup_deleted().map_err(message)?;
        #[cfg(any(windows, target_os = "linux", target_os = "android"))]
        let scan = self
            .changes
            .lock()
            .unwrap()
            .begin(&self.folder.directory, force);
        #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
        let scan = true;
        // Keep the large sync future off the Tauri command and scheduler stacks.
        let result = Box::pin(self.folder.sync_with_local_scan(
            &self.config.pairing,
            backup_deleted,
            force,
            scan,
        ))
        .await;
        #[cfg(any(windows, target_os = "linux", target_os = "android"))]
        {
            let mut changes = self.changes.lock().unwrap();
            match &result {
                Ok(report) => changes.completed(
                    report.files,
                    report.downloaded_bytes,
                    std::time::Instant::now(),
                ),
                Err(_) if scan => changes.retry(),
                Err(_) => {}
            }
        }
        result.map_err(message)
    }
}

impl services::Host for Repository {
    fn folder(&self) -> &FolderReplica {
        &self.folder
    }
    fn sync_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.sync
    }
    #[cfg(windows)]
    fn projection(&self) -> Option<&tokio::sync::Mutex<()>> {
        Some(&self.cloud.gate)
    }
    fn available(&self) -> bool {
        #[cfg(not(any(desktop, mobile)))]
        if self
            .config
            .volume
            .verify(&self.folder.directory, true)
            .is_err()
        {
            return false;
        }
        !self.paused()
            && self
                .folder
                .repository_pairing()
                .is_ok_and(|owner| owner.as_deref() == Some(self.config.pairing.as_str()))
    }
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
fn service_plugins(desktop: State<'_, Desktop>, id: Option<String>) -> Vec<services::Descriptor> {
    let prefs = desktop.preferences.lock().unwrap();
    services::Services::<Repository>::default()
        .catalog()
        .into_iter()
        .filter(|p| {
            prefs
                .plugins
                .effective(p.id, id.as_deref().unwrap_or_default())
        })
        .collect()
}

// Serialize changes with repository startup, pause, removal and per-service commands.
// Save before touching listeners. No preferences lock is held across await.
#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn plugin_manager(
    #[cfg(any(desktop, mobile))] _app: tauri::AppHandle,
    desktop: State<'_, Desktop>,
    request: rustsync::plugins::Request,
) -> Result<serde_json::Value, String> {
    use rustsync::plugins::Request;
    if let Request::Resolve {
        plugin,
        repo,
        version,
    } = &request
    {
        desktop.repository(repo).await?;
        return desktop
            .preferences
            .lock()
            .unwrap()
            .plugins
            .resolve(plugin, repo, version)
            .map_err(message);
    }
    #[cfg(all(feature = "media-library", any(desktop, mobile)))]
    let _guard = library::plugin_change(&desktop, &request).await;
    #[cfg(not(all(feature = "media-library", any(desktop, mobile))))]
    let _guard = desktop.folder_changes.lock().await;
    let builtins = services::Services::<Repository>::default();
    let catalog = builtins.catalog();
    let mut registry = desktop.preferences.lock().unwrap().plugins.clone();
    let repos = desktop.repositories.lock().await.clone();
    let target = match &request {
        Request::Set { plugin, repo, .. } => {
            if let Some(id) = repo
                && !repos.contains_key(id)
            {
                return Err("仓库不存在".into());
            }
            Some(plugin.clone())
        }
        Request::Toggle { plugin, .. } => Some(plugin.clone()),
        _ => None,
    };
    let compact = matches!(request, Request::Set { .. })
        && !catalog.iter().any(|d| Some(d.id) == target.as_deref());
    let revoke = match &request {
        Request::Upgrade { manifest } => Some(manifest.id.clone()),
        Request::Remove { plugin } => Some(plugin.clone()),
        _ => None,
    };
    let changing = !matches!(request, Request::List);
    if changing {
        registry.apply(request, &catalog).map_err(message)?;
    }
    let affected: Vec<_> = {
        let prefs = desktop.preferences.lock().unwrap();
        repos
            .keys()
            .filter(|id| {
                target.as_ref().is_some_and(|p| {
                    prefs.services.get(*id).is_some_and(|s| s.contains_key(p))
                        && prefs.plugins.effective(p, id) != registry.effective(p, id)
                })
            })
            .cloned()
            .collect()
    };
    // Finish all fallible awaits before committing and switching listeners.
    let mut guards = Vec::new();
    for id in &affected {
        guards.push(repos[id].sync.lock().await);
    }
    if changing {
        desktop.save(|prefs| prefs.plugins = registry.clone())?;
        #[cfg(all(desktop, feature = "media-library"))]
        library::reader::close_revoked(&_app, &registry);
        if let Some(id) = revoke {
            rustsync::plugin_io::revoke_plugin(&id);
        }
        if let Some(id) = &target {
            rustsync::plugin_io::revoke_scoped(id, |repo| registry.effective(id, repo));
        }
        if compact {
            return Ok(
                serde_json::json!({"patch":{"disabled":registry.disabled,"enabled_builtins":registry.enabled_builtins,"defaults":registry.defaults,"overrides":registry.overrides}}),
            );
        }
    }
    let mut warnings = Vec::new();
    let mut services = Vec::new();
    for desc in catalog {
        let enabled = registry.enabled(desc.id);
        let mut configured = Vec::new();
        let mut running = Vec::new();
        for (id, repo) in &repos {
            let config = desktop
                .preferences
                .lock()
                .unwrap()
                .services
                .get(id)
                .and_then(|s| s.get(desc.id))
                .cloned();
            if config
                .as_ref()
                .is_some_and(|c| builtins.configured(desc.id, c))
            {
                configured.push(id);
            }
            if target.as_deref() == Some(desc.id)
                && affected.contains(id)
                && let Err(e) = repo.services.lock().unwrap().switch(
                    repo,
                    desc.id,
                    registry.effective(desc.id, id) && !repo.paused(),
                    config.as_ref(),
                )
            {
                warnings.push(format!(
                    "{} · {}：{e}",
                    desc.name,
                    repo.folder.directory.display()
                ));
            }
            if repo.services.lock().unwrap().running(desc.id) {
                running.push(id);
            }
        }
        services.push(serde_json::json!({"descriptor":desc,"enabled":enabled,"configured":configured,"running":running}));
    }
    let bundled: Vec<_> = rustsync::plugins::bundled()
        .iter()
        .filter(|app| {
            cfg!(all(any(desktop, mobile), feature = "media-library")) || app.api_version != 4
        })
        .collect();
    Ok(
        serde_json::json!({"services":services,"registry":registry,"bundled":bundled,"warnings":warnings}),
    )
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn plugin_open(
    desktop: State<'_, Desktop>,
    plugin: String,
    id: String,
    path: String,
) -> Result<rustsync::plugin_io::Opened, String> {
    let _guard = desktop.folder_changes.lock().await;
    let name = path.rsplit('/').next().unwrap_or_default().to_owned();
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let access = {
        let prefs = desktop.preferences.lock().unwrap();
        prefs
            .plugins
            .manifest(&plugin)
            .filter(|m| {
                m.api_version == 3
                    && prefs.plugins.effective(&plugin, &id)
                    && m.extensions.contains(&ext)
            })
            .and_then(|m| m.access)
            .ok_or("插件没有此文件的读取权限")?
    };
    if desktop.repository(&id).await?.paused() {
        return Err("仓库已暂停".into());
    }
    let local = local_file(&desktop, &id, &path)
        .await
        .map_err(|_| "请先下载本机原件再打开".to_string())?;
    let permit = rustsync::plugin_io::DECODERS
        .acquire()
        .await
        .map_err(message)?;
    async_runtime::spawn_blocking(move || {
        let _permit = permit;
        let file = fs::File::open(local).map_err(message)?;
        rustsync::plugin_io::open(plugin, id, access, name, file).map_err(message)
    })
    .await
    .map_err(message)?
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn plugin_read(
    token: String,
    request: rustsync::plugin_io::ReadRequest,
) -> Result<Response, String> {
    let permit = rustsync::plugin_io::DECODERS
        .acquire()
        .await
        .map_err(message)?;
    async_runtime::spawn_blocking(move || {
        let _permit = permit;
        rustsync::plugin_io::read(&token, request)
            .map(Response::new)
            .map_err(message)
    })
    .await
    .map_err(message)?
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
fn plugin_close(token: String) {
    rustsync::plugin_io::close(&token);
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn service_command(
    desktop: State<'_, Desktop>,
    id: String,
    plugin: String,
    change: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let _change = desktop.folder_changes.lock().await;
    if !desktop
        .preferences
        .lock()
        .unwrap()
        .plugins
        .effective(&plugin, &id)
    {
        return Err("插件已在软件设置中停用".into());
    }
    let repo = desktop.repository(&id).await?;
    let _guard = repo.sync.lock().await;
    let config = desktop
        .preferences
        .lock()
        .unwrap()
        .services
        .get(&id)
        .and_then(|settings| settings.get(&plugin))
        .cloned();
    repo.services
        .lock()
        .unwrap()
        .command(&repo, &plugin, config.as_ref(), change, |next| {
            desktop.save(|p| {
                p.services
                    .entry(id.clone())
                    .or_default()
                    .insert(plugin.clone(), next);
            })
        })
        .map_err(message)
}

struct Desktop {
    #[cfg(target_os = "android")]
    storage: Arc<android::storage::Storage>,
    #[cfg(not(any(desktop, mobile)))]
    root: PathBuf,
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
        #[cfg(any(desktop, target_os = "ios"))]
        {
            directory.canonicalize().map_err(message)
        }
        #[cfg(not(any(desktop, mobile)))]
        self.destination(directory, false, false)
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
        if let Some(other) = config
            .repositories
            .values()
            .map(|entry| entry.directory.as_path())
            .chain(config.pending.values().map(|join| join.directory.as_path()))
            .chain(
                config
                    .removals
                    .values()
                    .map(|job| job.config.directory.as_path()),
            )
            .find(|other| {
                #[cfg(windows)]
                {
                    cloud::overlap(directory, other)
                }
                #[cfg(not(windows))]
                {
                    directory.starts_with(other) || other.starts_with(directory)
                }
            })
        {
            return Err(format!(
                "同步目录不能重叠，请选择其他目录。冲突目录为「{}」。",
                other.display()
            ));
        }
        if self.settings_path.starts_with(directory) {
            return Err("同步目录不能包含应用数据目录。".into());
        }
        Ok(())
    }

    async fn repository(&self, id: &str) -> Result<Arc<Repository>, String> {
        let repo = self
            .repositories
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| "同步文件夹已停止。".to_string())?;
        #[cfg(not(any(desktop, mobile)))]
        repo.config.volume.verify(&repo.folder.directory, false)?;
        Ok(repo)
    }

    async fn register_folder(
        &self,
        id: String,
        folder: FolderReplica,
        pairing: String,
    ) -> Result<(), String> {
        let config = RepositoryConfig {
            #[cfg(not(any(desktop, mobile)))]
            volume: self.volume(&folder.directory)?,
            directory: folder.directory.clone(),
            pairing,
        };
        let mut repositories = self.repositories.lock().await;
        if self.preferences.lock().unwrap().removals.contains_key(&id) {
            return Err("上次删除未完成，请重启后检查恢复提示".into());
        }
        self.save(|prefs| {
            prefs.pending.remove(&id);
            prefs.repositories.insert(id.clone(), config.clone());
        })?;
        repositories.insert(id, Arc::new(Repository::new(folder, config)));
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
fn is_android() -> bool {
    cfg!(target_os = "android")
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
fn device_id(receiver: State<'_, Receiver>) -> Result<String, String> {
    receiver.device_id().map_err(message)
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
fn transfer_status(receiver: State<'_, Receiver>) -> TransferSnapshot {
    receiver.transfer_status()
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn invitation_mode(pairing: String) -> Result<Option<SyncMode>, String> {
    Receiver::wait_for_invitation(&pairing)
        .await
        .map_err(message)?;
    Receiver::invitation_mode(&pairing).map_err(message)
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn invitation_preview(pairing: String) -> Result<(String, Option<SyncMode>), String> {
    let mode = invitation_mode(pairing.clone()).await?;
    let id = Receiver::repository_invitation_id(&pairing).map_err(message)?;
    Ok((id, mode))
}

#[derive(Serialize)]
struct RepositoryInfo {
    last_run: Option<SyncOutcome>,
    #[cfg(windows)]
    view_deletes: BTreeMap<String, String>,
    #[cfg(windows)]
    view_error: Option<String>,
    id: String,
    directory: PathBuf,
    backup_deleted: bool,
    sync_mode: SyncMode,
    paused: bool,
    pending: bool,
    join_error: Option<String>,
    rejected: bool,
    index: Option<IndexSnapshot>,
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn forget_peer(
    desktop: State<'_, Desktop>,
    id: String,
    device: String,
) -> Result<(), String> {
    let _guard = desktop.folder_changes.lock().await;
    let repo = desktop.repository(&id).await?;
    #[cfg(not(any(desktop, mobile)))]
    repo.config.volume.verify(&repo.folder.directory, true)?;
    async_runtime::spawn_blocking(move || repo.folder.forget_peer(&device).map_err(message))
        .await
        .map_err(message)?
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn list_folders(desktop: State<'_, Desktop>) -> Result<Vec<RepositoryInfo>, String> {
    folder_list(&desktop).await
}

async fn folder_list(desktop: &Desktop) -> Result<Vec<RepositoryInfo>, String> {
    let (repositories, mut result) = {
        let repositories = desktop.repositories.lock().await;
        let prefs = desktop.preferences.lock().unwrap();
        let pending = prefs
            .pending
            .iter()
            .map(|(id, join)| {
                let progress = join.progress.lock().unwrap();
                RepositoryInfo {
                    last_run: None,
                    #[cfg(windows)]
                    view_deletes: Default::default(),
                    #[cfg(windows)]
                    view_error: None,
                    id: id.clone(),
                    directory: join.directory.clone(),
                    backup_deleted: false,
                    sync_mode: join.mode,
                    paused: prefs.paused.contains(id),
                    pending: true,
                    join_error: progress.error.clone(),
                    rejected: progress.rejected,
                    index: None,
                }
            })
            .collect::<Vec<_>>();
        (repositories.clone(), pending)
    };
    let result = async_runtime::spawn_blocking(move || -> Result<_, String> {
        for (id, repo) in repositories {
            #[cfg(not(any(desktop, mobile)))]
            if repo
                .config
                .volume
                .verify(&repo.folder.directory, false)
                .is_err()
            {
                continue;
            }
            let index = repo
                .folder
                .index_with_local_directories(!cfg!(windows))
                .map_err(message)?;
            if let Some(index) = index {
                result.push(RepositoryInfo {
                    last_run: repo.last_run.lock().unwrap().clone(),
                    #[cfg(windows)]
                    view_deletes: repo.folder.view_deletes().map_err(message)?,
                    #[cfg(windows)]
                    view_error: repo.cloud.status.lock().unwrap().1.clone(),
                    id,
                    directory: repo.config.directory.clone(),
                    backup_deleted: repo.folder.backup_deleted().map_err(message)?,
                    sync_mode: repo.folder.sync_mode().map_err(message)?,
                    paused: repo.paused(),
                    pending: false,
                    join_error: None,
                    rejected: false,
                    index: Some(index),
                });
            }
        }
        result.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(result)
    })
    .await
    .map_err(message)??;
    Ok(result)
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn set_sync_paused(
    desktop: State<'_, Desktop>,
    id: String,
    paused: bool,
) -> Result<(), String> {
    change_pause(&desktop, &id, paused).await
}

async fn change_pause(desktop: &Desktop, id: &str, paused: bool) -> Result<(), String> {
    #[cfg(all(feature = "media-library", any(desktop, mobile)))]
    let _change = library::repository_change(desktop, id).await;
    #[cfg(not(all(feature = "media-library", any(desktop, mobile))))]
    let _change = desktop.folder_changes.lock().await;
    let pending = desktop.preferences.lock().unwrap().pending.get(id).cloned();
    if let Some(join) = pending {
        desktop.save(|prefs| {
            if paused {
                prefs.paused.insert(id.to_owned());
            } else {
                prefs.paused.remove(id);
            }
        })?;
        if paused {
            join.cancel().await;
        } else {
            join.progress.lock().unwrap().backoff = Default::default();
        }
        return Ok(());
    }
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
    let service_errors = if paused {
        rustsync::plugin_io::revoke_repo(id);
        repo.services.lock().unwrap().stop();
        vec![]
    } else {
        let settings = desktop.preferences.lock().unwrap().active_services(id);
        repo.services
            .lock()
            .unwrap()
            .restore(&repo, settings.as_ref())
    };
    *repo.backoff.lock().unwrap() = Default::default();
    #[cfg(any(windows, target_os = "linux", target_os = "android"))]
    {
        *repo.changes.lock().unwrap() = Default::default();
    }
    #[cfg(windows)]
    {
        drop(gate);
        drop(_policy);
        if !paused {
            cloud::resume(&repo);
        }
    }
    if !service_errors.is_empty() {
        return Err(format!("已恢复同步，但{}", service_errors.join("；")));
    }
    Ok(())
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn sync_folder(desktop: State<'_, Desktop>, id: String) -> Result<FolderSyncReport, String> {
    desktop.repository(&id).await?.sync(true).await
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn join_share(
    desktop: State<'_, Desktop>,
    receiver: State<'_, Receiver>,
    pairing: String,
    directory: PathBuf,
    mode: SyncMode,
    storage: Option<StorageKind>,
    confirmed: Option<bool>,
) -> Result<String, String> {
    queue_join(
        &desktop, &receiver, pairing, directory, mode, storage, confirmed,
    )
    .await
}

async fn queue_join(
    desktop: &Desktop,
    receiver: &Receiver,
    pairing: String,
    directory: PathBuf,
    mode: SyncMode,
    storage: Option<StorageKind>,
    confirmed: Option<bool>,
) -> Result<String, String> {
    Receiver::wait_for_invitation(&pairing)
        .await
        .map_err(message)?;
    let _guard = desktop.folder_changes.lock().await;
    let id = Receiver::repository_invitation_id(&pairing).map_err(message)?;
    {
        let prefs = desktop.preferences.lock().unwrap();
        if prefs.repositories.contains_key(&id)
            || prefs.pending.contains_key(&id)
            || prefs.removals.contains_key(&id)
        {
            return Err("此共享文件夹已添加。".into());
        }
    }
    let directory = desktop.sync_directory(&directory, true).await?;
    desktop.check_overlap(&directory)?;
    validate_creation(&directory, storage, confirmed)?;
    let folder = FolderReplica::open_async(receiver, &directory)
        .await
        .map_err(message)?;
    if let Some(current) = folder.repository_pairing().map_err(message)? {
        if Receiver::repository_id(&current).map_err(message)? != id {
            return Err("此目录已加入其他仓库".into());
        }
        folder.set_sync_mode(mode).map_err(message)?;
        desktop.register_folder(id.clone(), folder, current).await?;
        finish_creation(desktop, &id, storage).await?;
    } else {
        folder.initialize_files().map_err(message)?;
        let join = PendingJoin {
            #[cfg(not(any(desktop, mobile)))]
            volume: desktop.volume(&directory)?,
            directory,
            invitation: pairing.trim().to_owned(),
            mode,
            storage,
            progress: Default::default(),
        };
        desktop.save(|prefs| {
            prefs.pending.insert(id.clone(), join);
        })?;
    }
    Ok(id)
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn card_thumbnail(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
) -> Result<Response, String> {
    // A mounted Explorer path may hydrate an online-only body on open.
    // Use the validated working copy only when there is no cached preview.
    if let Ok(preview) = cached_preview(&desktop, &id, &path).await {
        return Ok(preview);
    }
    let repo = desktop.repository(&id).await?;
    async_runtime::spawn_blocking(move || {
        let local = repo.folder.local_path(&path).map_err(message)?;
        rustsync::browser_thumbnail(&local)
            .map(Response::new)
            .ok_or_else(|| "本机没有可用的缩略图".to_owned())
    })
    .await
    .map_err(message)?
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn preview_wav(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
) -> Result<Response, String> {
    let repo = desktop.repository(&id).await?;
    async_runtime::spawn_blocking(move || {
        let local = repo.folder.local_path(&path).map_err(message)?;
        let ext = local
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let file = fs::File::open(local).map_err(message)?;
        let bytes = if ext == "wav" {
            preview::wav(file).map_err(message)?
        } else {
            rustsync::audio_clip(file, &ext).map_err(message)?
        };
        Ok(Response::new(bytes))
    })
    .await
    .map_err(message)?
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn preview_video(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
) -> Result<Response, String> {
    let repo = desktop.repository(&id).await?;
    let local = repo.folder.local_path(&path).map_err(message)?;
    let ext = local
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(
        ext.as_str(),
        "mp4" | "m4v" | "mov" | "webm" | "mkv" | "avi" | "3gp" | "wmv"
    ) {
        return Err("不支持此视频格式".into());
    }
    #[cfg(target_os = "android")]
    let data = desktop.storage.video_cover(&local).await?;
    #[cfg(windows)]
    let data = async_runtime::spawn_blocking(move || cloud::video_cover(&local))
        .await
        .map_err(message)??;
    #[cfg(not(any(windows, target_os = "android")))]
    let data = async_runtime::spawn_blocking(move || -> Result<_, String> {
        use std::io::Read;
        // Browser clients extract a frame locally from a bounded blob.
        const LIMIT: u64 = 32 * 1024 * 1024;
        let file = fs::File::open(local).map_err(message)?;
        if file.metadata().map_err(message)?.len() > LIMIT {
            return Err("视频超过浏览器预览限制".into());
        }
        let mut bytes = Vec::new();
        file.take(LIMIT).read_to_end(&mut bytes).map_err(message)?;
        Ok(bytes)
    })
    .await
    .map_err(message)??;
    Ok(Response::new(data))
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn set_availability(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    availability: Availability,
    defer_downloads: Option<bool>,
) -> Result<(), String> {
    let repo = desktop.repository(&id).await?;
    apply_availability(&repo, path, availability, defer_downloads).await
}

async fn apply_availability(
    repo: &Repository,
    path: String,
    availability: Availability,
    defer_downloads: Option<bool>,
) -> Result<(), String> {
    if availability == Availability::Online
        && repo.folder.sync_mode().map_err(message)? == SyncMode::Full
    {
        return Err("全量同步不能释放本机副本".into());
    }
    // Keep the snapshot, releases and policy change together so sync cannot
    // re-fetch earlier files using the old pin policy. Match rebuild lock order.
    let _sync = if availability == Availability::Online {
        Some(repo.mutation_guard().await?)
    } else {
        None
    };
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
    let mut released = Vec::new();
    for file in files
        .into_iter()
        .filter(|file| path.is_empty() || file.path == path || file.path.starts_with(&prefix))
    {
        if file.local == (availability != Availability::Online) {
            if !file.local {
                // Already online-only, but it may still inherit a pending pin.
                // Keep it online even if releasing a sibling fails.
                released.push(file.path);
            } else {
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
        } else if availability == Availability::Online {
            released.push(file.path);
        }
    }
    if let Some(error) = error {
        // Keep inherited pins for failed files, but do not fetch successful
        // releases again when the sync lock is dropped.
        repo.folder
            .keep_released_online(&released)
            .map_err(message)?;
        return Err(error);
    }
    // A failed release must not schedule a delayed removal on the next reconnect.
    if availability == Availability::Online {
        repo.folder
            .set_policy(&path, availability)
            .map_err(message)?;
    }
    Ok(())
}

async fn repository_directory(desktop: &Desktop, id: &str) -> Result<PathBuf, String> {
    Ok(desktop.repository(id).await?.folder.directory.clone())
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn verify_local_blocks(
    desktop: State<'_, Desktop>,
    id: String,
) -> Result<rustsync::blocks::IntegrityReport, String> {
    let directory = repository_directory(&desktop, &id).await?;
    async_runtime::spawn_blocking(move || rustsync::blocks::verify(&directory).map_err(message))
        .await
        .map_err(message)?
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn version_document(
    desktop: State<'_, Desktop>,
    id: String,
    path: String,
    version: i64,
    working: bool,
) -> Result<rustsync::blocks::Document, String> {
    if !working {
        desktop
            .repository(&id)
            .await?
            .folder
            .ensure_history_body(version)
            .await
            .map_err(message)?;
    }
    let dir = repository_directory(&desktop, &id).await?;
    async_runtime::spawn_blocking(move || {
        rustsync::blocks::document(&dir, &path, version, working).map_err(message)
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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
    if matches!(action.as_str(), "restore" | "copy") {
        repo.folder
            .ensure_history_body(version.ok_or("缺少版本")?)
            .await
            .map_err(message)?;
    }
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

// Check before FolderReplica::open creates metadata or the invitation is queued.
fn validate_creation(
    directory: &Path,
    storage: Option<StorageKind>,
    confirmed: Option<bool>,
) -> Result<(), String> {
    if storage != Some(StorageKind::Blocks) {
        return Ok(());
    }
    if !cfg!(any(windows, all(target_os = "linux", not(desktop)))) {
        return Err("此设备不支持分块存储".into());
    }
    if confirmed != Some(true) {
        for entry in fs::read_dir(directory).map_err(message)? {
            let entry = entry.map_err(message)?;
            if entry.file_name() != ".RustSync" || !entry.file_type().map_err(message)?.is_dir() {
                return Err("BLOCK_CONVERSION_REQUIRED".into());
            }
        }
    }
    Ok(())
}

async fn finish_creation(
    desktop: &Desktop,
    id: &str,
    storage: Option<StorageKind>,
) -> Result<(), String> {
    let repo = desktop.repository(id).await?;
    repo.folder.enable_file_history().map_err(message)?;
    let current = repo.folder.storage_kind().map_err(message)?;
    if current == Some(StorageKind::Blocks) && storage != current {
        return Err("该目录已有分块仓库，请选择分块存储".into());
    }
    #[cfg(all(target_os = "linux", not(desktop)))]
    if storage == Some(StorageKind::Blocks) && current != storage {
        rebuild_server(&repo, StorageKind::Blocks).await?;
    }
    #[cfg(windows)]
    if storage == Some(StorageKind::Blocks) {
        cloud::switch(desktop, id, StorageKind::Blocks)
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
#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn storage_options(
    desktop: State<'_, Desktop>,
    id: String,
) -> Result<StorageSettings, String> {
    let repo = desktop.repository(&id).await?;
    let layout = repo.folder.storage_layout().map_err(message)?;
    Ok(StorageSettings {
        options: layout.options,
        kind: layout.kind,
        rebuilding: layout.rebuilding,
        supports_blocks: cfg!(any(windows, all(target_os = "linux", not(desktop)))),
    })
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn rebuild_storage(
    desktop: State<'_, Desktop>,
    id: String,
    target: StorageKind,
    confirmed: bool,
) -> Result<(), String> {
    if !confirmed {
        return Err("需要确认耗时的存储重建操作".into());
    }
    #[cfg(all(feature = "media-library", any(desktop, mobile)))]
    let _guard = library::repository_change(&desktop, &id).await;
    #[cfg(not(all(feature = "media-library", any(desktop, mobile))))]
    let _guard = desktop.folder_changes.lock().await;
    #[cfg(windows)]
    {
        cloud::switch(&desktop, &id, target).await
    }
    #[cfg(all(target_os = "linux", not(desktop)))]
    {
        let repo = desktop.repository(&id).await?;
        rebuild_server(&repo, target).await
    }
    #[cfg(not(any(windows, all(target_os = "linux", not(desktop)))))]
    {
        let _ = (id, target);
        Err("此设备不支持更改挂载类型".into())
    }
}

#[cfg(all(target_os = "linux", not(desktop)))]
async fn rebuild_server(repo: &Arc<Repository>, target: StorageKind) -> Result<(), String> {
    let _sync = repo.sync.lock().await;
    let _policy = repo.policy_changes.lock().await;
    repo.require_running()?;
    repo.config.volume.verify(&repo.folder.directory, true)?;
    let job = repo.clone();
    async_runtime::spawn_blocking(move || job.folder.rebuild_storage(target))
        .await
        .map_err(message)?
        .map_err(message)
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn delete_everywhere(
    desktop: State<'_, Desktop>,
    id: String,
    paths: std::collections::BTreeSet<String>,
    expected: BTreeMap<String, String>,
    revision: String,
) -> Result<(), String> {
    let repo = desktop.repository(&id).await?;
    let _sync = repo.mutation_guard().await?;
    #[cfg(windows)]
    let _projection = repo.cloud.gate.lock().await;
    let repository = repo.clone();
    async_runtime::spawn_blocking(move || {
        repository
            .folder
            .delete_selection(&paths, &expected, &revision)
    })
    .await
    .map_err(message)?
    .map_err(message)
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn start_share(
    desktop: State<'_, Desktop>,
    receiver: State<'_, Receiver>,
    directory: PathBuf,
    mode: SyncMode,
    storage: Option<StorageKind>,
    confirmed: Option<bool>,
) -> Result<String, String> {
    let _guard = desktop.folder_changes.lock().await;
    let directory = desktop.sync_directory(&directory, false).await?;
    desktop.check_overlap(&directory)?;
    validate_creation(&directory, storage, confirmed)?;
    let folder = FolderReplica::open_async(&receiver, &directory)
        .await
        .map_err(message)?;
    if folder.repository_pairing().map_err(message)?.is_none() {
        folder.initialize_files().map_err(message)?;
    }
    if let Some(pairing) = folder.repository_pairing().map_err(message)? {
        let existing = Receiver::repository_id(&pairing).map_err(message)?;
        let prefs = desktop.preferences.lock().unwrap();
        if prefs.repositories.contains_key(&existing) || prefs.pending.contains_key(&existing) {
            return Err("此同步文件夹已添加。".into());
        }
    }
    folder.set_sync_mode(mode).map_err(message)?;
    let pairing = Box::pin(folder.create_repository())
        .await
        .map_err(message)?;
    let id = Receiver::repository_id(&pairing).map_err(message)?;
    desktop.register_folder(id.clone(), folder, pairing).await?;
    finish_creation(&desktop, &id, storage).await?;
    Ok(id)
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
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

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn stop_share(
    #[cfg(any(desktop, mobile))] _app: tauri::AppHandle,
    desktop: State<'_, Desktop>,
    id: String,
    pending_only: Option<bool>,
) -> Result<(), String> {
    remove_local(&desktop, id, pending_only.unwrap_or(false), None, |_id| {
        #[cfg(all(desktop, feature = "media-library"))]
        library::reader::close_repo(&_app, _id);
    })
    .await
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn delete_repository(
    #[cfg(any(desktop, mobile))] _app: tauri::AppHandle,
    desktop: State<'_, Desktop>,
    id: String,
    directory: PathBuf,
    confirmed: bool,
) -> Result<(), String> {
    if !confirmed {
        return Err("请确认删除本机仓库".into());
    }
    remove_local(&desktop, id, false, Some(directory), |_id| {
        #[cfg(all(desktop, feature = "media-library"))]
        library::reader::close_repo(&_app, _id);
    })
    .await
}

#[cfg(all(test, desktop))]
async fn remove_share(desktop: &Desktop, id: String, pending_only: bool) -> Result<(), String> {
    remove_local(desktop, id, pending_only, None, |_| {}).await
}

async fn remove_local(
    desktop: &Desktop,
    id: String,
    pending_only: bool,
    delete: Option<PathBuf>,
    on_unregister: impl Fn(&str),
) -> Result<(), String> {
    #[cfg(all(feature = "media-library", any(desktop, mobile)))]
    let _guard = library::repository_change(desktop, &id).await;
    #[cfg(not(all(feature = "media-library", any(desktop, mobile))))]
    let _guard = desktop.folder_changes.lock().await;
    let pending = desktop
        .preferences
        .lock()
        .unwrap()
        .pending
        .get(&id)
        .cloned();
    if let Some(join) = pending {
        if delete.is_some() {
            return Err("等待中的仓库只能移除等待项".into());
        }
        join.cancel().await;
        return desktop.save(|prefs| {
            prefs.pending.remove(&id);
            prefs.paused.remove(&id);
        });
    }
    if pending_only {
        return Err("文件夹已结束等待，请刷新列表后重试。".into());
    }
    if desktop
        .preferences
        .lock()
        .unwrap()
        .removals
        .contains_key(&id)
    {
        return Err("上次删除未完成，请重启后检查恢复提示".into());
    }
    let repository = desktop.repositories.lock().await.get(&id).cloned();
    let _running = match &repository {
        Some(repo) => Some(repo.sync.lock().await),
        None => None,
    };
    let _policy = match &repository {
        Some(repo) => Some(repo.policy_changes.lock().await),
        None => None,
    };
    if let Some(directory) = &delete {
        let repo = repository.as_ref().ok_or("仓库已停止，请刷新")?;
        if directory != &repo.folder.directory
            || repo.config.directory != *directory
            || Receiver::repository_id(&repo.config.pairing).map_err(message)? != id
        {
            return Err("删除目标已变化，请刷新后重试".into());
        }
        #[cfg(not(any(desktop, mobile)))]
        repo.config.volume.verify(directory, true)?;
        repo.folder
            .check_removal(&repo.config.pairing)
            .map_err(message)?;
    }
    #[cfg(windows)]
    if let Some(repo) = &repository {
        cloud::stop(desktop, &id, repo, delete.is_some()).await?;
    }
    let staged = if let Some(directory) = delete {
        let repo = repository.as_ref().ok_or("仓库已停止")?.clone();
        let slot = tempfile::Builder::new()
            .prefix(".RustSync-removing-")
            .rand_bytes(16)
            .tempdir_in(&directory)
            .map_err(message)?;
        let job = PendingRemoval {
            config: repo.config.clone(),
            slot: slot.path().to_owned(),
            committed: false,
        };
        // Keep a failed export visible and paused, so restored files cannot be
        // published to peers and the user can resolve conflicts and retry.
        desktop.save(|prefs| {
            prefs.removals.insert(id.clone(), job.clone());
            prefs.paused.insert(id.clone());
            #[cfg(windows)]
            {
                prefs.cloud_roots.remove(&id);
                prefs.mount_cleanup.remove(&id);
            }
        })?;
        // A confirmed repository deletion has crossed the point where its
        // reader windows are useful. Close them before staging can touch the
        // working tree, including when staging later fails and is rolled back.
        on_unregister(&id);
        rustsync::plugin_io::revoke_repo(&id);
        repo.registration.lock().unwrap().take();
        repo.services.lock().unwrap().stop();
        #[cfg(any(windows, target_os = "linux", target_os = "android"))]
        {
            *repo.changes.lock().unwrap() = Default::default();
        }
        // The journal now owns the slot. Dropping this task must not remove
        // a TempDir that may already contain the only copy of the database.
        let slot = slot.keep();
        let result = async_runtime::spawn_blocking(move || {
            repo.folder
                .stage_removal(&repo.config.pairing, &slot)
                .map_err(message)
        })
        .await
        .map_err(message)?;
        if let Err(error) = result {
            job.resolve()?;
            desktop.save(|prefs| {
                prefs.removals.remove(&id);
            })?;
            return Err(format!("仓库已暂停，元数据仍保留。{error}"));
        }
        Some(job)
    } else {
        None
    };
    if let Err(error) = desktop.save(|prefs| {
        if let Some(job) = prefs.removals.get_mut(&id) {
            job.committed = true;
        }
        prefs.unregister(&id);
    }) {
        if let Some(job) = &staged {
            job.resolve()?;
            desktop.save(|prefs| {
                prefs.removals.remove(&id);
            })?;
        }
        return Err(error);
    }
    // The unregister commit succeeded. Invalidate dependents before another
    // registration can reuse the ID, even if final journal cleanup fails.
    if staged.is_none() {
        on_unregister(&id);
    }
    rustsync::plugin_io::revoke_repo(&id);
    if let Some(repo) = desktop.repositories.lock().await.remove(&id) {
        repo.services.lock().unwrap().stop();
        repo.registration.lock().unwrap().take();
    }
    if let Some(mut job) = staged {
        job.committed = true;
        async_runtime::spawn_blocking(move || job.resolve())
            .await
            .map_err(message)??;
        desktop.save(|prefs| {
            prefs.removals.remove(&id);
        })?;
    }
    Ok(())
}

// Caller holds folder_changes, including during the final confirmation check.
async fn stale_entries(desktop: &Desktop) -> Result<Vec<(String, PathBuf)>, String> {
    if desktop.startup.borrow().is_none() {
        return Err("正在恢复同步目录，请稍后重试。".into());
    }
    let candidates = {
        let running = desktop.repositories.lock().await;
        let prefs = desktop.preferences.lock().unwrap();
        prefs
            .repositories
            .iter()
            .filter(|(id, _)| {
                #[cfg(windows)]
                if prefs.mount_cleanup.contains(*id) {
                    return false;
                }
                !running.contains_key(*id)
                    && !prefs.pending.contains_key(*id)
                    && !prefs.removals.contains_key(*id)
            })
            .map(|(id, repo)| (id.clone(), repo.clone()))
            .collect::<Vec<_>>()
    };
    let mut result = Vec::new();
    for (id, config) in candidates {
        let directory = config.directory;
        #[cfg(not(any(desktop, mobile)))]
        if config.volume.verify_directory(&directory).is_err() {
            continue;
        }
        #[cfg(target_os = "android")]
        if !desktop
            .storage
            .can_restore(desktop.settings_path.parent().unwrap(), &directory)
            .await
        {
            continue;
        }
        if matches!(FolderReplica::missing_membership(&directory), Ok(true)) {
            result.push((id, directory));
        }
    }
    Ok(result)
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn stale_folders(desktop: State<'_, Desktop>) -> Result<Vec<(String, PathBuf)>, String> {
    let _guard = desktop.folder_changes.lock().await;
    stale_entries(&desktop).await
}

async fn unregister_stale(
    desktop: &Desktop,
    id: String,
    directory: PathBuf,
    confirmed: bool,
) -> Result<(), String> {
    let _guard = desktop.folder_changes.lock().await;
    if !confirmed
        || !stale_entries(desktop)
            .await?
            .iter()
            .any(|(key, path)| key == &id && path == &directory)
    {
        return Err("登记或目录状态已变化，请重新检查。".into());
    }
    desktop.save(|prefs| prefs.unregister(&id))?;
    rustsync::plugin_io::revoke_repo(&id);
    Ok(())
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn forget_stale(
    desktop: State<'_, Desktop>,
    id: String,
    directory: PathBuf,
    confirmed: bool,
) -> Result<(), String> {
    unregister_stale(&desktop, id, directory, confirmed).await
}

// The webview may subscribe before or after the native startup scan. Keep
// the completed report available even when no webview was listening.
async fn startup_report(
    mut report: tokio::sync::watch::Receiver<Option<Vec<String>>>,
) -> Result<Vec<String>, String> {
    let ready = report.wait_for(Option::is_some).await.map_err(message)?;
    Ok(ready.clone().unwrap_or_default())
}

#[cfg_attr(any(desktop, mobile), tauri::command)]
async fn startup_issues(desktop: State<'_, Desktop>) -> Result<Vec<String>, String> {
    startup_report(desktop.startup.subscribe()).await
}

async fn restore(desktop: &Desktop, receiver: &Receiver, mut prefs: Preferences) {
    let mut issues = Vec::new();
    // Recover before FolderReplica::open can create a fresh .RustSync.
    for (id, job) in std::mem::take(&mut prefs.removals) {
        #[cfg(target_os = "android")]
        if !desktop
            .storage
            .can_restore(
                desktop.settings_path.parent().unwrap(),
                &job.config.directory,
            )
            .await
        {
            issues.push(format!(
                "无法恢复删除，请检查存储权限和目录 {}",
                job.config.directory.display()
            ));
            prefs.repositories.remove(&id);
            continue;
        }
        let registered = prefs.repositories.get(&id);
        let consistent = Receiver::repository_id(&job.config.pairing)
            .is_ok_and(|actual| actual == id)
            && match registered {
                Some(config) => {
                    !job.committed
                        && config.directory == job.config.directory
                        && config.pairing == job.config.pairing
                }
                None => job.committed,
            };
        let result = if consistent {
            job.resolve().and_then(|()| {
                desktop.save(|p| {
                    p.removals.remove(&id);
                })
            })
        } else {
            Err(format!(
                "删除记录与仓库不匹配，请检查 {}",
                job.slot.display()
            ))
        };
        if let Err(error) = result {
            issues.push(error);
            prefs.repositories.remove(&id);
        }
    }
    for (id, config) in std::mem::take(&mut prefs.repositories) {
        #[cfg(target_os = "android")]
        if !desktop
            .storage
            .can_restore(desktop.settings_path.parent().unwrap(), &config.directory)
            .await
        {
            issues.push(format!(
                "无法访问「{}」。请在「软件设置 → 存储权限」允许访问所有文件，并检查文件夹是否存在。",
                config.directory.display()
            ));
            continue;
        }
        #[cfg(not(any(desktop, mobile)))]
        if config.volume.verify_directory(&config.directory).is_err() {
            issues.push(format!("仓库路径不可用 {}", config.directory.display()));
            continue;
        }
        match FolderReplica::restore_async(receiver, &config.directory, Some(&config.pairing)).await
        {
            Ok(folder) => {
                // folder_changes serializes startup and permission retries.
                // Never attach the result of a stale preferences snapshot.
                let paused = {
                    let current = desktop.preferences.lock().unwrap();
                    if current.removals.contains_key(&id)
                        || !current.repositories.get(&id).is_some_and(|saved| {
                            saved.directory == config.directory && saved.pairing == config.pairing
                        })
                    {
                        issues.push(format!("仓库登记已变化 {}", config.directory.display()));
                        continue;
                    }
                    current.paused.contains(&id)
                };
                let repo = Arc::new(Repository::with_pause(folder, config, paused));
                #[cfg(windows)]
                repo.cloud.hidden.store(
                    prefs.hidden_roots.contains(&id),
                    std::sync::atomic::Ordering::Relaxed,
                );
                #[cfg(windows)]
                if let Err(error) = cloud::restore_saved_root(
                    &repo,
                    prefs.cloud_roots.get(&id).cloned(),
                    prefs.mount_cleanup.contains(&id),
                )
                .await
                {
                    issues.push(format!(
                        "「{}」云文件连接失败，普通文件同步仍可使用：{error}",
                        repo.folder.directory.display()
                    ));
                }
                if !repo.paused() {
                    for error in repo
                        .services
                        .lock()
                        .unwrap()
                        .restore(&repo, prefs.active_services(&id).as_ref())
                    {
                        issues.push(format!("「{}」{error}", repo.folder.directory.display()));
                    }
                }
                desktop.repositories.lock().await.insert(id, repo);
            }
            Err(error) => issues.push(format!("「{}」\n{error:#}", config.directory.display())),
        }
    }
    desktop.startup.send_replace(Some(issues));
}

// Only poll completed tasks under folder_changes. An unreachable inviter must
// never hold up another folder, a pause, or removal of the waiting entry.
async fn poll_joins(desktop: &Desktop, receiver: &Receiver) {
    let _guard = desktop.folder_changes.lock().await;
    let pending = {
        let prefs = desktop.preferences.lock().unwrap();
        prefs
            .pending
            .iter()
            .filter(|(id, _)| !prefs.paused.contains(*id))
            .map(|(id, join)| (id.clone(), join.clone()))
            .collect::<Vec<_>>()
    };
    for (id, join) in pending {
        #[cfg(target_os = "android")]
        if !desktop
            .storage
            .can_restore(desktop.settings_path.parent().unwrap(), &join.directory)
            .await
        {
            join.progress.lock().unwrap().error =
                Some("无法访问接收目录，请检查手机文件夹权限。".into());
            continue;
        }
        #[cfg(not(any(desktop, mobile)))]
        if let Err(error) = join.volume.verify(&join.directory, true) {
            join.progress.lock().unwrap().error = Some(error);
            continue;
        }
        let task = {
            let mut progress = join.progress.lock().unwrap();
            if progress.rejected || !progress.backoff.due() {
                continue;
            }
            match &progress.task {
                Some(task) if !task.is_finished() => continue,
                Some(_) => progress.task.take().unwrap(),
                None => {
                    progress.task = Some(tokio::spawn(attempt_join(
                        receiver.clone(),
                        join.directory.clone(),
                        join.invitation.clone(),
                        join.mode,
                    )));
                    continue;
                }
            }
        };
        let failure = match task.await {
            Ok(Ok((folder, pairing))) => {
                match desktop.register_folder(id.clone(), folder, pairing).await {
                    Ok(()) => {
                        if let Err(error) = finish_creation(desktop, &id, join.storage).await {
                            #[cfg(windows)]
                            if let Ok(repo) = desktop.repository(&id).await {
                                repo.cloud.status.lock().unwrap().1 = Some(error.clone());
                            }
                            eprintln!("{}: {error}", join.directory.display());
                        }
                        continue;
                    }
                    Err(error) => JoinFailure::Local(error),
                }
            }
            Ok(Err(error)) => error,
            Err(error) => JoinFailure::Local(message(error)),
        };
        let mut progress = join.progress.lock().unwrap();
        progress.backoff.record(None);
        progress.error = match failure {
            JoinFailure::Offline => None,
            JoinFailure::Local(error) => Some(error),
            JoinFailure::Expired => {
                progress.rejected = true;
                Some("临时共享码已过期。请移除此项后使用新共享码添加。".into())
            }
            JoinFailure::Rejected => {
                progress.rejected = true;
                Some("共享码无效、已过期或已使用。请移除此项后使用新共享码添加。".into())
            }
        };
    }
}

async fn schedule(desktop: &Desktop, receiver: &Receiver) {
    tokio::join!(schedule_joins(desktop, receiver), schedule_sync(desktop));
}

async fn schedule_joins(desktop: &Desktop, receiver: &Receiver) {
    loop {
        if !desktop.preferences.lock().unwrap().pending.is_empty() {
            poll_joins(desktop, receiver).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn schedule_sync(desktop: &Desktop) {
    let mut interval = tokio::time::interval(Duration::from_secs(3));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tasks = tokio::task::JoinSet::new();
    #[cfg(target_os = "android")]
    let mut scheduled = None;
    loop {
        #[cfg(any(windows, target_os = "linux", target_os = "android"))]
        let periodic = tokio::select! {
            _ = interval.tick() => true,
            _ = working_tree::changed() => false,
        };
        #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
        interval.tick().await;
        while tasks.try_join_next().is_some() {}
        #[cfg(target_os = "android")]
        {
            let active = desktop
                .repositories
                .lock()
                .await
                .values()
                .any(|r| !r.paused());
            if scheduled != Some(active) {
                match desktop.storage.schedule_sync(active).await {
                    Ok(()) => scheduled = Some(active),
                    Err(e) => eprintln!("Schedule background sync: {e}"),
                }
            }
        }
        for repository in desktop.repositories.lock().await.values().cloned() {
            #[cfg(not(any(desktop, mobile)))]
            if repository
                .config
                .volume
                .verify(&repository.folder.directory, false)
                .is_err()
            {
                repository.registration.lock().unwrap().take();
                continue;
            }
            if repository.paused() {
                continue;
            }
            #[cfg(windows)]
            if periodic {
                cloud::schedule(&repository);
            }
            #[cfg(any(windows, target_os = "linux", target_os = "android"))]
            let due = repository.changes.lock().unwrap().due(
                periodic,
                repository.backoff.lock().unwrap().due(),
                std::time::Instant::now(),
            );
            #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
            let due = repository.backoff.lock().unwrap().due();
            if due && repository.sync.try_lock().is_ok() {
                tasks.spawn(async move {
                    if let Err(error) = repository.sync(false).await {
                        eprintln!("Sync {}: {error}", repository.folder.directory.display());
                    }
                });
            }
        }
    }
}

#[cfg(all(test, desktop))]
#[test]
fn releasing_a_pinned_folder_waits_for_sync_and_stays_online() {
    check_folder_release(false);
}

#[cfg(all(test, desktop))]
#[test]
fn partial_release_keeps_successes_online_and_failed_files_pinned() {
    check_folder_release(true);
}

#[cfg(all(test, desktop))]
fn check_folder_release(partial: bool) {
    async_runtime::block_on(async {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let a = Receiver::open_device(&root.join("a")).unwrap();
        let b = Receiver::open_device(&root.join("b")).unwrap();
        let _an = a.start_peer("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let _bn = b.start_peer("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let source = root.join("source");
        let directory = root.join("target");
        std::fs::create_dir_all(source.join("docs")).unwrap();
        std::fs::create_dir(&directory).unwrap();
        let fa = FolderReplica::open(&a, &source).unwrap();
        let fb = FolderReplica::open(&b, &directory).unwrap();
        fa.initialize_files().unwrap();
        fb.initialize_files().unwrap();
        for name in ["docs/a", "docs/b", "docs/c"] {
            std::fs::write(source.join(name), name).unwrap();
        }
        fa.create_repository().await.unwrap();
        let _serve = fa.serve();
        let invitation = fa.share_code(ShareCodeKind::Temporary).await.unwrap();
        Box::pin(fb.sync(&invitation, true, false)).await.unwrap();
        // The inherited pin has not downloaded c yet when the user releases docs.
        fb.set_sync_mode(SyncMode::Selective).unwrap();
        fb.release("docs/c").await.unwrap();
        fb.set_policy("docs", Availability::Pinned).unwrap();
        let pairing = fb.repository_pairing().unwrap().unwrap();
        let repo = Repository::new(fb, RepositoryConfig { directory, pairing });
        if partial {
            std::fs::write(source.join("docs/b"), "edited").unwrap();
        }
        let guard = repo.sync.lock().await;
        let mut release = Box::pin(apply_availability(
            &repo,
            "docs".into(),
            Availability::Online,
            None,
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut release)
                .await
                .is_err()
        );
        assert!(repo.policy_changes.try_lock().is_ok());
        for name in ["docs/a", "docs/b"] {
            assert!(repo.folder.directory.join(name).exists());
        }
        drop(guard);
        let result = release.await;
        if partial {
            assert!(result.is_err());
            assert!(!repo.folder.directory.join("docs/a").exists());
            assert!(repo.folder.directory.join("docs/b").exists());
            let files = repo.folder.index().unwrap().unwrap().files;
            assert!(files.iter().any(|f| f.path == "docs/a" && !f.pinned));
            assert!(files.iter().any(|f| f.path == "docs/b" && f.pinned));
            assert!(files.iter().any(|f| f.path == "docs/c" && !f.pinned));
            std::fs::write(source.join("docs/b"), "docs/b").unwrap();
        } else {
            result.unwrap();
        }
        for force in [false, true] {
            assert_eq!(repo.sync(force).await.unwrap().downloaded_bytes, 0);
            let run = repo.last_run.lock().unwrap().clone().unwrap();
            assert!(run.last_exchange_ms.is_some());
            assert!(run.peers.unwrap().succeeded > 0);
            assert!(run.error.is_none());
            assert!(!repo.folder.directory.join("docs/a").exists());
            assert_eq!(repo.folder.directory.join("docs/b").exists(), partial);
            assert!(!repo.folder.directory.join("docs/c").exists());
        }
    });
}
