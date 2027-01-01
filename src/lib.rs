mod audio;
pub use audio::audio_clip;
pub mod blocks;
mod catalog;
mod changes;
mod chunking;
mod delta;
mod folder;
mod hosts;
mod measure;
mod network;
mod peer;
pub mod plugin_io;
pub mod plugins;
mod presence;
mod rename;
pub mod services;
#[cfg(all(feature = "sftp", any(windows, target_os = "linux")))]
mod sftp;
mod share_code;
pub mod snapshots;
mod storage;
mod thumbnail;
#[cfg(all(feature = "webdav", any(windows, target_os = "linux")))]
pub mod webdav;
pub use storage::{Availability, IndexQuality, StorageKind, StorageLayout, StorageOptions};
mod index_task;
pub use index_task::IndexProgress;
pub use thumbnail::{browser_thumbnail, normalize_cover};
mod transfer;
pub use transfer::TransferSnapshot;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use catalog::{Catalog, Share};
pub use folder::{FolderReplica, SyncMode};
use iroh::EndpointId;
#[cfg(feature = "media-library")]
pub use plugins::library::ReadingPosition;
pub use presence::mesh::{NetworkRoute, NetworkStatus};
pub use presence::{SharedConnection, SharedConnectionEvent};
use serde::Serialize;
pub use share_code::{InvitationExpired, ShareCodeKind};

#[derive(Debug)]
pub struct InvitationRejected;

impl std::fmt::Display for InvitationRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("共享码无效、已过期或已使用")
    }
}

impl std::error::Error for InvitationRejected {}

/// Local device state shared by the CLI and desktop receiver.
#[derive(Clone)]
pub struct Receiver {
    state: PathBuf,
    identity_state: PathBuf,
    router: network::Router,
    direct_hosts: Arc<std::sync::RwLock<Vec<String>>>,
    direct_peers: network::DirectPeers,
    listener: Arc<Mutex<Option<peer::Addresses>>>,
}

pub struct PeerNode {
    running: Option<network::RunningShare>,
    peer: network::Peer,
    listener: Arc<Mutex<Option<peer::Addresses>>>,
    announcements: Option<tokio::task::JoinHandle<()>>,
    subscriptions: tokio::task::JoinHandle<()>,
}

// abort() only requests cancellation. A task inside synchronous SQLite
// work can still own a Windows handle until its future has been dropped.
async fn wait_cancelled(task: &mut tokio::task::JoinHandle<()>, label: &'static str) -> Result<()> {
    match tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .with_context(|| format!("timed out stopping {label}"))?
    {
        Err(e) if !e.is_cancelled() => Err(e).context(label),
        _ => Ok(()),
    }
}

impl PeerNode {
    pub fn pairing(&self) -> String {
        self.peer.to_string()
    }

    pub fn bound(&self) -> SocketAddr {
        self.running.as_ref().expect("running peer node").bound
    }

    pub async fn stop(mut self) -> Result<()> {
        if let Some(task) = &self.announcements {
            task.abort();
        }
        self.subscriptions.abort();
        let result = self.running.take().expect("running peer node").stop().await;
        wait_cancelled(&mut self.subscriptions, "peer subscriptions").await?;
        if let Some(task) = &mut self.announcements {
            wait_cancelled(task, "peer announcements").await?;
        }
        result
    }
}

impl Drop for PeerNode {
    fn drop(&mut self) {
        if let Some(task) = self.announcements.take() {
            task.abort();
        }
        self.subscriptions.abort();
        let mut listener = self
            .listener
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if listener
            .as_ref()
            .is_some_and(|listen| listen.address == self.peer.addr)
        {
            *listener = None;
        }
    }
}

#[derive(Serialize)]
pub struct IndexSnapshot {
    pub peer: String,
    pub files: Vec<FileStatus>,
    pub directories: Vec<String>,
    pub delete_revision: String,
    #[serde(skip)]
    pub directory_versions: BTreeMap<String, String>,
    pub predefined_hosts: Vec<String>,
    pub peers: Vec<String>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub forgotten: BTreeSet<String>,
    pub member_names: BTreeMap<String, String>,
    pub inventory_times: BTreeMap<String, u64>,
    pub share_id: Option<String>,
    pub publisher_name: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct FileStatus {
    pub path: String,
    pub content_hash: String,
    pub size: u64,
    pub modified_ms: Option<u64>,
    pub created_ms: Option<u64>,
    pub local: bool,
    pub has_preview: bool,
    pub dimensions: Option<[u32; 2]>,
    pub pinned: bool,
    pub expires_ms: Option<u64>,
    pub holders: Vec<String>,
}

pub struct Preview {
    pub path: PathBuf,
    pub jpeg: Vec<u8>,
}

/// Automatic jobs back off after consecutive failed polls. Manual runs never wait.
#[derive(Default)]
pub struct SyncBackoff {
    failures: u32,
    until: Option<std::time::Instant>,
}

impl SyncBackoff {
    pub fn due(&self) -> bool {
        self.until
            .is_none_or(|deadline| std::time::Instant::now() >= deadline)
    }

    pub fn record(&mut self, report: Option<&FolderSyncReport>) {
        if report.is_some_and(|r| r.peers.attempted == 0 || r.peers.succeeded > 0) {
            *self = Self::default();
            return;
        }
        self.failures = (self.failures + 1).min(4);
        self.until = Some(std::time::Instant::now() + network::reconnect_delay(self.failures));
    }
}

struct PolledIndex {
    entries: Vec<catalog::FileEntry>,
    peers: PeerSync,
    collisions: Vec<changes::FileCollision>,
}

/// Results of this index poll only. Offline edits remain valid without a reply.
#[derive(Clone, Copy, Default, Serialize, Debug, PartialEq, Eq)]
pub struct PeerSync {
    pub attempted: usize,
    pub succeeded: usize,
    pub reused: usize,
}

impl PeerSync {
    pub fn warning(self) -> Option<&'static str> {
        match (self.attempted, self.succeeded) {
            (0, _) => Some("暂无可查询的对端，仅使用本地索引"),
            (_, 0) => Some("对端均未响应，仅使用本地索引"),
            (a, b) if b < a => Some("部分对端未响应"),
            _ => None,
        }
    }
}

#[derive(Serialize)]
pub struct FolderSyncReport {
    pub peers: PeerSync,
    pub files: usize,
    /// Bytes received as file data, excluding protocol framing and thumbnails.
    pub downloaded_bytes: u64,
}

#[derive(Clone, Serialize)]
pub struct ShareInfo {
    pub backup_deleted: bool,
    pub directory: PathBuf,
    pub pairing: String,
    pub listen_addr: SocketAddr,
    pub files: usize,
    pub entries: Vec<FileStatus>,
    pub directories: Vec<String>,
    pub allowed: Vec<String>,
    pub member_names: BTreeMap<String, String>,
    pub inventory_times: BTreeMap<String, u64>,
    pub predefined_hosts: Vec<String>,
    pub share_id: String,
    pub sync_mode: SyncMode,
}

pub struct PublishedShare {
    info: ShareInfo,
    running: network::RunningShare,
    state: PathBuf,
    host_folder: PathBuf,
    uses_codes: bool,
}

impl PublishedShare {
    pub fn info(&self) -> &ShareInfo {
        &self.info
    }

    pub async fn current_info(&self) -> Result<ShareInfo> {
        let mut info = self.info.clone();
        if self.uses_codes {
            let (state, folder) = (self.state.clone(), self.host_folder.clone());
            info.allowed = tokio::task::spawn_blocking(move || {
                Catalog::open(&state)?.share_members(folder.as_os_str().as_encoded_bytes())
            })
            .await??;
        }
        Ok(info)
    }

    pub async fn share_code(&self, kind: ShareCodeKind) -> Result<String> {
        ensure!(
            self.uses_codes,
            "this share uses manually authorized devices"
        );
        let (state, folder) = (self.state.clone(), self.host_folder.clone());
        let token = tokio::task::spawn_blocking(move || {
            Catalog::open(&state)?.share_code(folder.as_os_str().as_encoded_bytes(), kind)
        })
        .await??;
        let mut addresses = self.info.predefined_hosts.clone();
        for host in &self.running.local_hosts {
            if !addresses.contains(host) {
                addresses.push(host.clone());
            }
        }
        share_code::encode(self.running.peer, addresses, token)
    }

    pub fn set_predefined_hosts(&mut self, hosts: &[String]) -> Result<Vec<String>> {
        let hosts = hosts::normalize(hosts)?;
        Catalog::open(&self.state)?.set_predefined_hosts(
            "published",
            self.host_folder.as_os_str().as_encoded_bytes(),
            &hosts,
        )?;
        self.info.predefined_hosts = hosts.clone();
        Ok(hosts)
    }

    pub async fn stop(self) -> Result<()> {
        self.running.stop().await
    }
}

pub struct ReplicaRegistration {
    registered: bool,
    peers: network::DirectPeers,
    router: network::Router,
    state: PathBuf,
    subscriptions: tokio::task::JoinHandle<()>,
    announcements: tokio::task::JoinHandle<()>,
}

impl ReplicaRegistration {
    /// Unregister and wait for the two local workers before removing storage.
    /// Inbound sessions are owned by the node, which must also be stopped.
    pub async fn stop(mut self) -> Result<()> {
        self.cancel();
        wait_cancelled(&mut self.subscriptions, "folder subscriptions").await?;
        wait_cancelled(&mut self.announcements, "folder announcements").await
    }

    fn cancel(&mut self) {
        if !std::mem::take(&mut self.registered) {
            return;
        }
        self.router.replicas.write().unwrap().remove(&self.state);
        self.subscriptions.abort();
        self.announcements.abort();
        self.peers.polls.clear();
    }
}

impl Drop for ReplicaRegistration {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub struct HostedShare {
    indexing: tokio::sync::Mutex<()>,
    downloads: transfer::Downloads,
    directory: PathBuf,
    state: PathBuf,
    namespace: peer::ShareId,
    origin: Arc<network::Origin>,
    receiver: Receiver,
}

const NO_HOLDER: &str = "没有已连接且持有完整文件的设备，暂时保留本地文件。";

impl HostedShare {
    pub fn ensure_release_peer(&self) -> Result<()> {
        ensure!(
            self.origin.has_release_peer(&self.receiver.direct_peers),
            NO_HOLDER
        );
        Ok(())
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn id(&self) -> String {
        presence::share_label(self.namespace)
    }

    fn pairing(&self) -> Result<network::Peer> {
        let listen = self
            .receiver
            .listen_address()
            .context("device listener is offline")?;
        Ok(network::Peer {
            id: self.receiver.device_id()?.parse()?,
            addr: listen.address,
            share: Some(self.namespace),
        })
    }

    pub async fn refresh(&self, force: bool) -> Result<()> {
        self.scan_directory(force).await?;
        self.update_images(true).await
    }

    pub async fn scan_directory(&self, force: bool) -> Result<()> {
        let origin = self.origin.clone();
        tokio::task::spawn_blocking(move || origin.share.refresh(std::time::Instant::now(), force))
            .await??;
        Ok(())
    }

    /// Periodic scans can continue while a previous batch is processing images.
    pub async fn update_images(&self, wait: bool) -> Result<()> {
        let _guard = if wait {
            self.indexing.lock().await
        } else if let Ok(guard) = self.indexing.try_lock() {
            guard
        } else {
            return Ok(());
        };
        let origin = self.origin.clone();
        tokio::task::spawn_blocking(move || origin.share.generate_images(origin.share.snapshot()))
            .await?
    }

    pub async fn info(&self) -> Result<ShareInfo> {
        let pairing = self.pairing();
        let (origin, state, directory, share_id) = (
            self.origin.clone(),
            self.state.clone(),
            self.directory.clone(),
            self.id(),
        );
        let identity: EndpointId = self.receiver.device_id()?.parse()?;
        let namespace = self.namespace;
        tokio::task::spawn_blocking(move || {
            let catalog = Catalog::open(&state)?;
            let offline = catalog.evicted()?;
            let policy = catalog.load_storage()?;
            let reports = catalog.reports(&share_id)?;
            let entries: Vec<_> = origin
                .share
                .snapshot()
                .into_iter()
                .map(|entry| -> Result<FileStatus> {
                    let dimensions = if policy.options.metadata {
                        catalog.dimensions(&entry.hash)?
                    } else {
                        None
                    };
                    let local =
                        !offline.contains_key(&entry.path) || origin.share.open(&entry).is_ok();
                    let mut holds: Vec<_> = reports
                        .copies
                        .iter()
                        .filter(|(_, files)| files.get(&entry.path) == Some(&entry.hash))
                        .map(|(id, _)| id.clone())
                        .collect();
                    // A reserved copy is known even before its next inventory arrives.
                    if let Some((held, device)) = offline.get(&entry.path)
                        && held.hash == entry.hash
                        && !holds.contains(&device.to_string())
                    {
                        holds.push(device.to_string());
                    }
                    Ok(FileStatus {
                        dimensions,
                        pinned: policy.policy(&entry.path) == Some(Availability::Pinned),
                        expires_ms: local.then(|| policy.expires(&entry.path)).flatten(),
                        path: entry.path,
                        content_hash: entry.hash,
                        size: entry.size,
                        modified_ms: entry
                            .times
                            .as_ref()
                            .and_then(|times| times.modified?.unix_millis()),
                        created_ms: entry
                            .times
                            .as_ref()
                            .and_then(|times| times.created?.unix_millis()),
                        local,
                        has_preview: policy.options.thumbnails && entry.preview_hash.is_some(),
                        holders: holds,
                    })
                })
                .collect::<Result<Vec<_>>>()?;

            let allowed = catalog.share_members(directory.as_os_str().as_encoded_bytes())?;
            let member_names = catalog.member_names(identity, namespace)?;
            let (pairing, listen_addr) = pairing.map_or_else(
                |_| (String::new(), SocketAddr::from(([0, 0, 0, 0], 0))),
                |pairing| (pairing.to_string(), pairing.addr),
            );
            let root =
                cap_std::fs::Dir::open_ambient_dir(&directory, cap_std::ambient_authority())?;
            let directories = folder::directories(&root)?;
            Ok(ShareInfo {
                backup_deleted: catalog.backup_deleted()?,
                directory,
                share_id,
                pairing,
                listen_addr,
                files: entries.len(),
                entries,
                directories,
                allowed,
                member_names,
                inventory_times: reports.times,
                sync_mode: catalog.sync_mode()?,
                predefined_hosts: Vec::new(),
            })
        })
        .await?
    }

    pub fn offline_preview(&self, path: &str) -> Result<Vec<u8>> {
        ensure!(self.storage_options()?.thumbnails, "未开启缩略图缓存。");
        let file = self
            .origin
            .share
            .snapshot()
            .into_iter()
            .find(|entry| entry.path == path)
            .context("file is not in the shared index")?;
        self.origin
            .share
            .preview(&file.preview_hash.context("没有已缓存的缩略图。")?)
    }

    pub fn touch(&self, path: &str) -> Result<()> {
        storage::Storage::touch(&self.state, path)
    }

    // An alternate source may restore a file while the reserved member is offline.
    // Serialize cleanup with new reservations so a retry cannot undo a later hold.
    async fn retry_unholds(&self) -> Result<()> {
        let catalog = Catalog::open(&self.state)?;
        if catalog.pending_unholds()?.is_empty() {
            return Ok(());
        }
        let _guard = self.origin.lock().await?;
        let client = self.host_client()?;
        let connected = client.hold_candidates([])?;
        let evicted = catalog.evicted()?;
        for (entry, holder) in catalog.pending_unholds()? {
            let renewed = evicted
                .get(&entry.path)
                .is_some_and(|(file, id)| *id == holder && file.hash == entry.hash);
            if renewed
                || (connected.contains(&holder)
                    && client.hold(holder, &entry, false).await.unwrap_or(false))
            {
                catalog.forget_unhold(&entry, holder)?;
            }
        }
        Ok(())
    }

    pub async fn expire(&self) -> Result<()> {
        self.retry_unholds().await?;
        let storage = storage::Storage::load(&self.state)?;
        // Online-only releases are applied explicitly to existing files. A future
        // local addition must not be evicted just because its parent was released.
        if storage.options.idle_days == 0 {
            return Ok(());
        }
        let files = self.origin.share.snapshot();
        if storage.options.idle_days > 0
            && files
                .iter()
                .any(|file| !storage.accessed.contains_key(&file.path))
        {
            storage::Storage::update(&self.state, |saved| {
                for file in &files {
                    saved
                        .accessed
                        .entry(file.path.clone())
                        .or_insert_with(storage::now);
                }
            })?;
        }
        if self.ensure_release_peer().is_err() {
            return Ok(());
        }
        let copies = self.origin.copies();
        let offloaded = Catalog::open(&self.state)?.evicted()?;
        for file in files {
            let should_release = storage
                .expires(&file.path)
                .is_some_and(|at| at <= storage::now());
            if should_release
                && !offloaded.contains_key(&file.path)
                && copies
                    .values()
                    .any(|peer| peer.get(&file.path) == Some(&file.hash))
            {
                let _ = self.release(&file.path).await;
            }
        }
        Ok(())
    }

    pub fn storage_options(&self) -> Result<StorageOptions> {
        Ok(Catalog::open(&self.state)?.storage_config()?.options)
    }

    pub fn set_storage_options(&self, options: StorageOptions) -> Result<()> {
        storage::set_options(&self.state, options)
    }

    pub fn set_policy(&self, path: &str, policy: Availability) -> Result<()> {
        storage::set_policy(&self.state, path, policy)
    }

    pub fn set_backup_deleted(&self, enabled: bool) -> Result<()> {
        Catalog::open(&self.state)?.set_backup_deleted(enabled)
    }

    pub async fn delete_everywhere(
        &self,
        path: &str,
        expected: &BTreeMap<String, String>,
    ) -> Result<()> {
        self.origin
            .delete(path, &folder::deletion_digest(path, expected)?)
            .await
    }

    pub async fn rename(&self, path: &str, destination: &str) -> Result<()> {
        self.origin.rename(path, destination).await
    }

    pub async fn release(&self, path: &str) -> Result<u64> {
        use cap_std::{ambient_authority, fs::Dir};
        self.ensure_release_peer()?;
        let _guard = self.origin.lock().await?;
        let entry = self
            .origin
            .share
            .snapshot()
            .into_iter()
            .find(|entry| entry.path == path)
            .context("file is not in the shared index")?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        let local = folder::hash_file(&root, path)?;
        if local.is_none() {
            return Ok(0);
        }
        ensure!(
            local == Some(entry.hash.clone()),
            "file has changed since the last synchronization"
        );
        let client = self.host_client()?;
        let mut holder = None;
        let preferred = self
            .origin
            .copies()
            .into_iter()
            .filter(|(_, files)| files.get(path) == Some(&entry.hash))
            .filter_map(|(member, _)| member.parse().ok());
        for peer in client.hold_candidates(preferred)? {
            if client.hold(peer, &entry, true).await.unwrap_or(false) {
                holder = Some(peer);
                break;
            }
        }
        let holder = holder.context(NO_HOLDER)?;
        ensure!(
            folder::hash_file(&root, path)? == local,
            "file changed while checking other copies"
        );
        // The background worker may still be indexing this newly added or renamed image.
        let entry = if thumbnail::supported(path) && entry.preview_hash.is_none() {
            let origin = self.origin.clone();
            let copy = entry.clone();
            tokio::task::spawn_blocking(move || origin.share.generate_images(vec![copy])).await??;
            self.origin
                .share
                .entry(path, &entry.hash)
                .context("文件已变更")?
        } else {
            entry
        };
        let catalog = Catalog::open(&self.state)?;
        catalog.set_evicted(&entry, holder)?;
        if let Err(error) = folder::remove_verified(&root, &self.state, path, &entry.hash) {
            catalog.clear_evicted(path)?;
            let _ = client.hold(holder, &entry, false).await;
            return Err(error);
        }
        blocks::forget(&self.state, path, None)?;
        Ok(entry.size)
    }

    pub fn cancel_download(&self, path: &str, queued: bool) -> bool {
        self.downloads.cancel(path, queued)
    }

    pub async fn download(&self, path: &str) -> Result<u64> {
        use cap_std::{ambient_authority, fs::Dir};
        let catalog = Catalog::open(&self.state)?;
        let Some((entry, holder)) = catalog.evicted()?.remove(path) else {
            storage::Storage::touch(&self.state, path)?;
            return Ok(0);
        };
        let client = self.host_client()?;
        let job = self.downloads.begin(path, true).context("此文件正在下载")?;
        let ((cached, bytes), _guard) = job
            .fetch(async {
                let body = client.restore_from_members(holder, &entry).await?;
                Ok((body, self.origin.lock().await?))
            })
            .await?
            .context("下载已停止")?;
        let root = Dir::open_ambient_dir(&self.directory, ambient_authority())?;
        ensure!(
            root.symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
            "本地已存在同名文件，请先处理后恢复共享文件。"
        );
        network::prepare_target(&root, Path::new(path))?;
        let (mut tmp, slot) = folder::temporary_slot(&root, &self.directory, "staging")?;
        std::io::copy(&mut cached.reopen()?, tmp.as_file_mut())?;
        folder::apply_times(tmp.as_file(), &entry)?;
        tmp.as_file().sync_all()?;
        root.rename(slot, &root, path)?;
        catalog.finish_restore(&entry, holder)?;
        storage::Storage::touch(&self.state, path)?;
        if client.hold_candidates([holder])?.contains(&holder)
            && client.hold(holder, &entry, false).await.unwrap_or(false)
        {
            catalog.forget_unhold(&entry, holder)?;
        }
        self.origin.share.refresh_since(std::time::Instant::now())?;
        Ok(bytes)
    }

    fn host_client(&self) -> Result<network::ReplicaClient<'_>> {
        let identity = Catalog::open(&self.receiver.identity_state)?.identity()?;
        let origin = self.pairing()?;
        let ticket = peer::Ticket::issue(&identity, self.namespace, identity.public())?;
        let stamp = peer::Stamp::issue(&identity, self.namespace, 1, [0; 32])?;
        Ok(network::ReplicaClient {
            identity,
            origin,
            replica: peer::Replica {
                ticket,
                stamp: Some(stamp),
                block_upload: false,
                paged_upload: false,
            },
            listen: self.receiver.listen_address(),
            state: &self.state,
            direct_peers: &self.receiver.direct_peers,
            fetch_previews: false,
        })
    }

    pub fn set_sync_mode(&self, mode: SyncMode) -> Result<()> {
        Catalog::open(&self.state)?.set_sync_mode(mode)
    }

    pub async fn share_code(&self, kind: ShareCodeKind) -> Result<String> {
        let pairing = self.pairing()?;
        let alternatives = self
            .receiver
            .listen_address()
            .context("device listener is offline")?
            .alternatives;
        let (state, directory) = (self.state.clone(), self.directory.clone());
        let (token, mode) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut catalog = Catalog::open(&state)?;
            let token = catalog.share_code(directory.as_os_str().as_encoded_bytes(), kind)?;
            Ok((token, catalog.sync_mode()?))
        })
        .await??;
        share_code::encode_with_mode(pairing, alternatives, token, Some(mode))
    }
}

impl Drop for HostedShare {
    fn drop(&mut self) {
        self.origin.stop();
        self.receiver
            .router
            .origins
            .write()
            .unwrap()
            .remove(&self.namespace);
    }
}

impl Receiver {
    /// Device state holds identity and keys only. A folder becomes reachable
    /// exclusively through an explicit FolderReplica::serve registration.
    pub fn open_device(state: &Path) -> Result<Self> {
        let device = Self::open(state)?;
        device.router.replicas.write().unwrap().clear();
        Ok(device)
    }

    pub fn open(state: &Path) -> Result<Self> {
        fs::create_dir_all(state)
            .with_context(|| format!("create state at {}", state.display()))?;
        let state = state.canonicalize().context("resolve state directory")?;
        let router = network::Router {
            identity_state: state.clone(),
            ..Default::default()
        };
        router
            .replicas
            .write()
            .unwrap()
            .insert(state.clone(), Default::default());
        Ok(Self {
            identity_state: state.clone(),
            state,
            router,
            direct_hosts: Arc::default(),
            direct_peers: network::DirectPeers::default(),
            listener: Arc::default(),
        })
    }

    pub fn set_direct_hosts(&self, hosts: &[SocketAddr]) -> Result<()> {
        ensure!(
            hosts.iter().all(|addr| addr.port() != 0
                && !addr.ip().is_unspecified()
                && !addr.ip().is_multicast()),
            "invalid direct endpoint"
        );
        *self.direct_hosts.write().unwrap() = hosts.iter().map(SocketAddr::to_string).collect();
        Ok(())
    }

    fn with_direct_hosts(&self, mut hosts: Vec<String>) -> Vec<String> {
        for host in self.direct_hosts.read().unwrap().iter() {
            if !hosts.contains(host) {
                hosts.push(host.clone());
            }
        }
        hosts
    }

    fn received_hosts(&self, catalog: &Catalog, origin: network::Peer) -> Result<Vec<String>> {
        Ok(self.with_direct_hosts(
            catalog.predefined_hosts("received", origin.to_string().as_bytes())?,
        ))
    }

    pub fn network_status(&self) -> NetworkStatus {
        self.direct_peers.presence.status()
    }
    pub fn configure_relay(&self, enabled: bool, kib: u32) {
        self.direct_peers.presence.configure(enabled, kib)
    }
    pub fn set_device_name(&self, name: String) {
        *self.direct_peers.device_name.write().unwrap() = Some(name);
        self.direct_peers
            .persistent_tracking
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn repository_id(pairing: &str) -> Result<String> {
        let peer = pairing.parse::<network::Peer>()?;
        ensure!(peer.is_repository(), "不支持旧版发布式仓库");
        Ok(peer.folder_id())
    }

    pub async fn wait_for_invitation(connection: &str) -> Result<()> {
        if let Some(code) = share_code::decode(connection.trim())? {
            code.credential.wait_for_activation().await?;
        }
        Ok(())
    }

    pub fn repository_invitation_id(invitation: &str) -> Result<String> {
        let code = share_code::repository(invitation)?;
        code.credential.check()?;
        Ok(code.peer.folder_id())
    }

    /// Recover pending joins (including an already installed index) after a
    /// restart. Expiry gates admission, not the identity of a saved repository.
    pub fn saved_invitation_id(invitation: &str) -> Result<String> {
        Ok(share_code::repository(invitation)?.peer.folder_id())
    }

    pub fn invitation_mode(connection: &str) -> Result<Option<SyncMode>> {
        let Some(code) = share_code::decode(connection.trim())? else {
            return Ok(None);
        };
        code.credential.check()?;
        Ok(code.mode)
    }

    async fn member_share_code(&self, kind: ShareCodeKind) -> Result<String> {
        let mut catalog = Catalog::open(&self.state)?;
        let (origin, replica) = catalog
            .replica_owner()?
            .context("share membership is required")?;
        let saved = catalog.predefined_hosts("received", origin.to_string().as_bytes())?;
        if origin.share.is_some()
            && self
                .router
                .replicas
                .read()
                .unwrap()
                .contains_key(&self.state)
            && let Some(addresses) = self.listen_address()
        {
            let key = Catalog::open(&self.identity_state)?.identity()?;
            let route = peer::Route {
                ticket: replica.ticket,
                announcement: peer::Announcement::new(
                    &key,
                    origin.id,
                    addresses,
                    self.direct_peers.device_name.read().unwrap().as_deref(),
                )?,
            };
            if origin.is_repository() {
                let repository =
                    Catalog::open(&self.identity_state)?.repository_key(origin, None)?;
                let members = catalog.routes(route.ticket.share)?;
                return share_code::encode_repository(
                    &repository,
                    kind,
                    catalog.sync_mode()?,
                    route,
                    members,
                );
            }
            let token = catalog.share_code(&route.ticket.share, kind)?;
            return share_code::encode_invitation(
                origin,
                Vec::new(),
                token,
                Some(catalog.sync_mode()?),
                Some(route),
            );
        }
        ensure!(!origin.is_repository(), "请先启动本机监听并启用此仓库");
        let (token, mode) = self
            .replica_client(origin, replica)?
            .invite(&self.with_direct_hosts(saved.clone()), kind)
            .await?;
        share_code::encode_with_mode(origin, saved, token, Some(mode))
    }

    pub fn folder_id(&self, connection: &str) -> Result<String> {
        let connection = connection.trim();
        let peer = if let Some(code) = share_code::decode(connection)? {
            code.peer
        } else {
            self.parse_pairing(connection.lines().next().unwrap_or_default())?
        };
        Ok(peer.folder_id())
    }

    fn parse_pairing(&self, pairing: &str) -> Result<network::Peer> {
        if pairing.contains('@') || pairing.starts_with("rs3-") {
            return pairing.parse();
        }
        let (id, share) = match pairing.split_once('/') {
            Some((id, share)) => (id, Some(*blake3::Hash::from_hex(share)?.as_bytes())),
            None => (pairing, None),
        };
        let addr = self
            .direct_hosts
            .read()
            .unwrap()
            .first()
            .context("add the remote IP and listening port in predefined hosts first")?
            .parse()?;
        Ok(network::Peer {
            id: id.parse()?,
            addr,
            share,
        })
    }

    pub fn in_folder(&self, directory: &Path) -> Result<Self> {
        Ok(self.with_folder_state(folder::metadata_directory(directory)?))
    }

    fn with_folder_state(&self, state: PathBuf) -> Self {
        let mut receiver = self.clone();
        receiver.state = state;
        receiver.direct_peers.polls = Default::default();
        receiver
    }

    pub fn serve_folder(&self) -> ReplicaRegistration {
        let registration = network::discovery::Registration::new(&self.state, &self.identity_state);
        self.router
            .replicas
            .write()
            .unwrap()
            .insert(self.state.clone(), registration);
        let receiver = self.clone();
        let subscriptions = tokio::spawn(receiver.clone().subscribe_presence());
        let announcements = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut offset = 0;
            loop {
                interval.tick().await;
                let _ = receiver.announce_peer(offset).await;
                offset = (offset + 4) % peer::MAX_ROUTES;
            }
        });
        ReplicaRegistration {
            registered: true,
            peers: self.direct_peers.clone(),
            router: self.router.clone(),
            state: self.state.clone(),
            subscriptions,
            announcements,
        }
    }

    pub async fn host_folder(&self, directory: &Path) -> Result<HostedShare> {
        let directory = directory
            .canonicalize()
            .context("resolve shared directory")?;
        ensure!(
            !self.identity_state.starts_with(&directory),
            "application data cannot be inside a shared folder"
        );
        let state = folder::metadata_directory(&directory)?;
        let identity = Catalog::open(&self.identity_state)?.identity()?;
        let namespace = *blake3::keyed_hash(
            &identity.to_bytes(),
            directory.as_os_str().as_encoded_bytes(),
        )
        .as_bytes();
        let origin = {
            let directory = directory.clone();
            let state = state.clone();
            let peers = self.direct_peers.clone();
            tokio::task::spawn_blocking(move || {
                let share = Share::scan(&directory, &state)?;
                let access = network::ShareAccess::Codes {
                    state: state.clone(),
                    folder: directory,
                };
                network::Origin::new(identity, access, share, &peers, state, namespace)
            })
            .await??
        };
        let origin = Arc::new(origin);
        let mut origins = self.router.origins.write().unwrap();
        ensure!(
            !origins.contains_key(&namespace),
            "this folder is already published"
        );
        origins.insert(namespace, origin.clone());
        Ok(HostedShare {
            indexing: Default::default(),
            downloads: Default::default(),
            directory,
            state,
            namespace,
            origin,
            receiver: self.clone(),
        })
    }

    pub fn device_id(&self) -> Result<String> {
        Ok(Catalog::open(&self.identity_state)?
            .identity()?
            .public()
            .to_string())
    }

    pub fn index(&self) -> Result<Option<IndexSnapshot>> {
        Catalog::open(&self.state)?.index(&self.state)
    }

    /// Read active transfers and this instance's cumulative file and wire bytes.
    pub fn transfer_status(&self) -> TransferSnapshot {
        self.direct_peers.transfers.snapshot(self.network_status())
    }

    /// Observe device IDs with active direct sessions on this instance.
    pub fn direct_peers(&self) -> tokio::sync::watch::Receiver<BTreeMap<String, usize>> {
        self.direct_peers.watch()
    }

    /// Observe the current connection edges reported by members of each share.
    pub fn shared_connections(&self) -> tokio::sync::watch::Receiver<BTreeSet<SharedConnection>> {
        self.direct_peers.presence.connections()
    }

    /// Receive connection and disconnection transitions for shared connection edges.
    pub fn shared_connection_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<SharedConnectionEvent> {
        self.direct_peers.presence.events()
    }

    /// Attach one-shot CLI operations to a saved network. Never publish an
    /// ephemeral listening address or register folders on this client.
    pub async fn join_saved_network(&self) -> Result<Option<PeerNode>> {
        if Catalog::open(&self.state)?.replica_owner()?.is_none() {
            return Ok(None);
        }
        let identity = Catalog::open(&self.identity_state)?.identity()?;
        let running = network::start_replica(
            identity,
            "0.0.0.0:0".parse()?,
            network::Router::default(),
            self.direct_peers.clone(),
        )
        .await?;
        let subscriptions = tokio::spawn(self.clone().subscribe_presence());
        Ok(Some(PeerNode {
            peer: running.peer,
            running: Some(running),
            listener: self.listener.clone(),
            subscriptions,
            announcements: None,
        }))
    }

    /// Serve the active share's signed index and locally cached files to its members.
    pub async fn start_peer(&self, bind: SocketAddr) -> Result<PeerNode> {
        let identity = Catalog::open(&self.identity_state)?.identity()?;
        let running = network::start_replica(
            identity,
            bind,
            self.router.clone(),
            self.direct_peers.clone(),
        )
        .await?;
        let peer = running.peer;
        let mut listener = self
            .listener
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        ensure!(listener.is_none(), "a peer listener is already running");
        *listener = Some(peer::Addresses {
            address: peer.addr,
            alternatives: running.local_hosts.iter().take(16).cloned().collect(),
        });
        drop(listener);
        let receiver = self.clone();
        let serve_root = self
            .router
            .replicas
            .read()
            .unwrap()
            .contains_key(&self.state);
        let root = receiver.clone();
        let subscriptions = tokio::spawn(async move {
            if serve_root {
                root.subscribe_presence().await;
            }
        });
        let announcements = tokio::spawn(async move {
            if !serve_root {
                return;
            }
            if let Err(error) = receiver.enroll_existing_share().await {
                eprintln!("Could not enroll the saved share: {error:#}");
            }
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut offset = 0;
            loop {
                interval.tick().await;
                if let Err(error) = receiver.announce_peer(offset).await {
                    eprintln!("Could not announce peer: {error:#}");
                }
                offset = (offset + 4) % peer::MAX_ROUTES;
            }
        });
        Ok(PeerNode {
            running: Some(running),
            peer,
            listener: self.listener.clone(),
            announcements: Some(announcements),
            subscriptions,
        })
    }

    async fn subscribe_presence(self) {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut links = tokio::task::JoinSet::new();
        let mut active = BTreeSet::new();
        let mut retry_at = BTreeMap::new();
        let mut scope = None;
        loop {
            interval.tick().await;
            self.direct_peers.presence.maintain();
            while let Some(result) = links.try_join_next() {
                if let Ok(id) = result {
                    let (id, elapsed) = id;
                    active.remove(&id);
                    let failures = if elapsed >= Duration::from_secs(30) {
                        0
                    } else {
                        retry_at
                            .get(&id)
                            .map_or(0u32, |&(_, n)| n)
                            .saturating_add(1)
                            .min(5)
                    };
                    let delay = network::reconnect_delay(failures);
                    retry_at.insert(id, (tokio::time::Instant::now() + delay, failures));
                }
            }
            let Ok(catalog) = Catalog::open(&self.state) else {
                continue;
            };
            let Ok(current) = catalog.replica_owner() else {
                continue;
            };
            let Some((origin, replica)) = current else {
                if scope.take().is_some() {
                    links.shutdown().await;
                    active.clear();
                    retry_at.clear();
                }
                continue;
            };
            let Ok(hosts) = self.received_hosts(&catalog, origin) else {
                continue;
            };
            let Ok(client) = self.replica_client(origin, replica) else {
                continue;
            };
            let Ok(targets) = client.presence_targets(hosts) else {
                continue;
            };
            let current = (client.replica.ticket.share, origin);
            if scope.as_ref() != Some(&current) {
                links.shutdown().await;
                active.clear();
                retry_at.clear();
                scope = Some(current);
            }
            let Ok(group) = client.group() else {
                continue;
            };
            let mut member_links = active.iter().filter(|id| **id != origin.id).count();
            for (peer, hosts) in targets {
                let member = peer.id != origin.id;
                if member && member_links >= peer::MAX_ROUTES {
                    continue;
                }
                if retry_at
                    .get(&peer.id)
                    .is_none_or(|(retry, _)| *retry <= tokio::time::Instant::now())
                    && active.insert(peer.id)
                {
                    member_links += usize::from(member);
                    let (identity, ticket, group) = (
                        client.identity.clone(),
                        client.replica.ticket.clone(),
                        group.clone(),
                    );
                    let direct_peers = self.direct_peers.clone();
                    let reverse_state =
                        (!member && self.state != self.identity_state).then(|| self.state.clone());
                    links.spawn(async move {
                        let started = tokio::time::Instant::now();
                        let _ = network::follow_presence(
                            identity,
                            peer,
                            hosts,
                            ticket,
                            group,
                            direct_peers,
                            reverse_state,
                        )
                        .await;
                        (peer.id, started.elapsed())
                    });
                }
            }
        }
    }

    async fn enroll_existing_share(&self) -> Result<()> {
        let catalog = Catalog::open(&self.state)?;
        if let Some(origin) = catalog.source()?
            && catalog.replica(origin)?.is_none()
        {
            self.refresh_index(origin, true, None, None, false, false)
                .await?;
        }
        Ok(())
    }

    async fn announce_peer(&self, offset: usize) -> Result<()> {
        let catalog = Catalog::open(&self.state)?;
        if let Some((origin, replica)) = catalog.replica_owner()? {
            let hosts = self.received_hosts(&catalog, origin)?;
            let client = self.replica_client(origin, replica)?;
            // Check on resume and roughly once a minute while isolated.
            // Connected members already exchange routes through PeerHello.
            if origin.is_repository()
                && offset.is_multiple_of(24)
                && client.group()?.connected().is_empty()
                && !client.candidates()?.is_empty()
            {
                let _ = self.rediscover_members(origin).await;
            }
            client.announce(&hosts, offset).await?;
        }
        Ok(())
    }

    fn listen_address(&self) -> Option<peer::Addresses> {
        self.listener
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn replica_client<'a>(
        &'a self,
        origin: network::Peer,
        replica: peer::Replica,
    ) -> Result<network::ReplicaClient<'a>> {
        Ok(network::ReplicaClient {
            identity: Catalog::open(&self.identity_state)?.identity()?,
            origin,
            replica,
            listen: self.listen_address(),
            state: &self.state,
            direct_peers: &self.direct_peers,
            fetch_previews: self.state == self.identity_state
                || Catalog::open(&self.state)?
                    .storage_config()?
                    .options
                    .thumbnails,
        })
    }

    pub async fn sync(&self, connection: &str) -> Result<usize> {
        Ok(self.sync_connection(connection, None, false).await?.1.len())
    }

    /// Try the supplied routes and persist them when the index is saved.
    pub async fn sync_with_hosts(&self, connection: &str, hosts: &[String]) -> Result<usize> {
        Ok(self
            .sync_connection(connection, Some(hosts), false)
            .await?
            .1
            .len())
    }

    /// Refresh the shared folder and make all its current file versions available offline.
    pub async fn sync_all(
        &self,
        connection: &str,
        hosts: Option<&[String]>,
    ) -> Result<FolderSyncReport> {
        let (peer, mut entries, peers) = self.sync_connection(connection, hosts, false).await?;
        entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        let mut catalog = Catalog::open(&self.state)?;
        let mut downloaded_bytes = 0_u64;
        for entry in &entries {
            let (_, received) = self
                .get_once(&mut catalog, peer, entry)
                .await
                .with_context(|| format!("sync {}", entry.path))?;
            downloaded_bytes = downloaded_bytes.saturating_add(received);
        }
        catalog.check_index(peer, &entries)?;
        Ok(FolderSyncReport {
            peers,
            files: entries.len(),
            downloaded_bytes,
        })
    }

    async fn sync_connection(
        &self,
        connection: &str,
        host_override: Option<&[String]>,
        force: bool,
    ) -> Result<(network::Peer, Vec<catalog::FileEntry>, PeerSync)> {
        let (peer, index) = self
            .read_directory(connection, host_override, force, false)
            .await?;
        Ok((peer, index.entries, index.peers))
    }

    async fn read_directory(
        &self,
        connection: &str,
        host_override: Option<&[String]>,
        force: bool,
        directory_only: bool,
    ) -> Result<(network::Peer, PolledIndex)> {
        let connection = connection.trim();
        let (peer, mut hosts, token) = if let Some(code) = share_code::decode(connection)? {
            if code.peer.is_repository() {
                self.join_with_hints(code.peer, code.hints, code.credential)
                    .await?;
                (code.peer, code.hosts, None)
            } else if let Some(route) = code.inviter {
                self.enroll_via_member(code.peer, route, code.credential)
                    .await?;
                (code.peer, code.hosts, None)
            } else {
                (code.peer, code.hosts, Some(code.credential.token))
            }
        } else {
            let mut lines = connection.lines();
            let peer = self.parse_pairing(lines.next().unwrap_or_default().trim())?;
            (peer, lines.map(str::to_owned).collect(), None)
        };
        if let Some(override_hosts) = host_override {
            hosts = override_hosts.to_vec();
        }
        let hosts = hosts::normalize(&hosts)?;
        let save_hosts = host_override.is_some() || !hosts.is_empty();
        let index = self
            .refresh_index(
                peer,
                false,
                save_hosts.then_some(hosts.as_slice()),
                token,
                force,
                directory_only,
            )
            .await?;
        Ok((peer, index))
    }

    pub fn set_predefined_hosts(&self, pairing: &str, hosts: &[String]) -> Result<Vec<String>> {
        let peer: network::Peer = pairing.trim().parse()?;
        let hosts = hosts::normalize(hosts)?;
        Catalog::open(&self.state)?.set_predefined_hosts(
            "received",
            peer.to_string().as_bytes(),
            &hosts,
        )?;
        Ok(hosts)
    }

    /// 重新拉取发布端索引并落库；文件改动后不需要重启发布端。
    async fn refresh_index(
        &self,
        peer: network::Peer,
        only_current: bool,
        host_override: Option<&[String]>,
        token: Option<[u8; 32]>,
        force: bool,
        directory_only: bool,
    ) -> Result<PolledIndex> {
        // 串行化同一状态目录的索引同步，包括其他进程。缩略图从检查缓存到
        // 提交索引之间，不能被另一轮同步的垃圾回收删除。
        let state = self.state.clone();
        let sync_lock = tokio::task::spawn_blocking(move || Catalog::lock_sync(&state)).await??;
        let mut catalog = Catalog::open(&self.state)?;
        if only_current {
            ensure!(
                catalog.source()? == Some(peer),
                "the selected publisher changed during download"
            );
        }
        let predefined_hosts = match host_override {
            Some(hosts) => self.with_direct_hosts(hosts.to_vec()),
            None => self.received_hosts(&catalog, peer)?,
        };
        let previous = catalog.replica(peer)?;
        if peer.is_repository() {
            let replica = previous.context("请用任一成员的共享码加入仓库")?;
            let client = self.replica_client(peer, replica.clone())?;
            replica.ticket.verify(
                peer.id,
                peer.share.context("missing repository ID")?,
                client.identity.public(),
            )?;
            let index = Box::pin(client.repository_changes(
                &predefined_hosts,
                directory_only,
                |changes| {
                    if changes.is_empty() && host_override.is_none() {
                        Ok(catalog.replica_index(replica.ticket.share)?.1)
                    } else {
                        catalog.save_index(peer, &[], host_override, Some(&replica), changes, false)
                    }
                },
            ))
            .await?;
            if let Err(error) = Catalog::collect_in_background(&self.state, Some(sync_lock)).await {
                eprintln!("Cache cleanup skipped: {error:#}");
            }
            return Ok(index);
        }
        let origin = network::fetch_index(
            Catalog::open(&self.identity_state)?.identity()?,
            peer,
            &predefined_hosts,
            network::IndexOptions {
                token,
                force,
                fetch_previews: self.state == self.identity_state
                    || Catalog::open(&self.state)?
                        .storage_config()?
                        .options
                        .thumbnails,
            },
            &self.state,
            &self.direct_peers,
            self.listen_address(),
        )
        .await;
        let offline = origin.is_err();
        let mut peers = PeerSync {
            attempted: 1,
            succeeded: usize::from(!offline),
            reused: 0,
        };
        let mut fetched = match (origin, previous.clone()) {
            (Ok(fetched), _) => fetched,
            (Err(error), None) => return Err(error),
            (Err(error), Some(replica)) => {
                let desktop = peer.share.is_some() && self.state != self.identity_state;
                let client = self.replica_client(peer, replica.clone())?;
                let mut changes = Vec::new();
                let mut explored = BTreeSet::new();
                let mut best: Option<network::FetchedIndex> = None;
                while explored.len() < peer::MAX_ROUTES
                    && let Some(candidate) = client
                        .candidates()?
                        .into_iter()
                        .find(|candidate| !explored.contains(&candidate.id))
                {
                    explored.insert(candidate.id);
                    peers.attempted += 1;
                    if let Ok(mut index) = client.index(candidate).await {
                        peers.succeeded += 1;
                        changes.append(&mut index.changes);
                        if best
                            .as_ref()
                            .and_then(|index| index.replica.as_ref())
                            .is_none_or(|best| {
                                index
                                    .replica
                                    .as_ref()
                                    .is_some_and(|replica| replica.revision() > best.revision())
                            })
                        {
                            best = Some(index);
                        }
                    }
                }
                let mut fetched = match best {
                    Some(index) => index,
                    None if desktop && token.is_none() => {
                        let (replica, entries) = catalog.signed_base(replica.ticket.share)?;
                        replica
                            .legacy_stamp()?
                            .verify(peer.id, replica.ticket.share, &entries)?;
                        network::FetchedIndex::cached(replica, entries)
                    }
                    None => return Err(error),
                };
                fetched.changes = changes;
                fetched
            }
        };
        if !offline
            && peer.share.is_some()
            && self.state != self.identity_state
            && !directory_only
            && let Some(replica) = fetched.replica.as_ref()
            && let Ok(changes) = self
                .replica_client(peer, replica.clone())?
                .neighbor_changes()
                .await
        {
            fetched.changes.extend(changes);
        }
        if fetched.replica.is_none()
            && let Some(previous) = previous
        {
            // Keep the exact signed copy even when an older origin omits peer enrollment.
            if peer::digest(&fetched.entries)? == previous.legacy_stamp()?.digest {
                if previous.legacy_stamp()?.times_signature.is_some() {
                    fetched.entries = catalog.signed_base(previous.ticket.share)?.1;
                }
                fetched.replica = Some(previous);
            }
        }
        if let Some(next) = fetched.replica.as_ref()
            && next.legacy_stamp()?.times_signature.is_none()
            && let Some(old) = catalog.replica(peer)?
            && old.ticket.share == next.ticket.share
            && old.legacy_stamp()?.times_signature.is_some()
            && old.revision() == next.revision()
            && old.legacy_stamp()?.digest == next.legacy_stamp()?.digest
        {
            fetched.entries = catalog.signed_base(old.ticket.share)?.1;
            fetched.replica = Some(old);
        }
        fetched.entries = catalog.save_index(
            peer,
            &fetched.entries,
            host_override,
            fetched.replica.as_ref(),
            std::mem::take(&mut fetched.changes),
            offline,
        )?;
        fetched.finish_images(&self.state, directory_only).await;
        if let Err(error) = Catalog::collect_in_background(&self.state, Some(sync_lock)).await {
            eprintln!("Cache cleanup skipped: {error:#}");
        }
        Ok(PolledIndex {
            entries: fetched.entries,
            peers,
            collisions: Vec::new(),
        })
    }

    /// 下载时发现发布端内容和索引不一致，就刷新索引再试一次。
    pub async fn get(&self, path: &str) -> Result<PathBuf> {
        Ok(self.get_with_stats(path).await?.0)
    }

    /// Fetch a file and return its local path and transferred file bytes.
    pub async fn get_with_stats(&self, path: &str) -> Result<(PathBuf, u64)> {
        let mut catalog = Catalog::open(&self.state)?;
        let (peer, entry) = catalog.lookup(path)?;
        match self.get_once(&mut catalog, peer, &entry).await {
            Err(error) if error.downcast_ref::<network::StaleFile>().is_some() => {
                self.refresh_index(peer, true, None, None, false, false)
                    .await?;
                let (current, entry) = catalog.lookup(path)?;
                ensure!(
                    current == peer,
                    "the selected publisher changed during download"
                );
                self.get_once(&mut catalog, peer, &entry).await
            }
            result => result,
        }
    }

    async fn get_once(
        &self,
        catalog: &mut Catalog,
        peer: network::Peer,
        entry: &catalog::FileEntry,
    ) -> Result<(PathBuf, u64)> {
        self.get_with_mode(catalog, peer, entry, true).await
    }

    async fn get_with_mode(
        &self,
        catalog: &mut Catalog,
        peer: network::Peer,
        entry: &catalog::FileEntry,
        allow_parts: bool,
    ) -> Result<(PathBuf, u64)> {
        if let Some(path) = catalog.materialize(peer, entry, &self.state, None)? {
            return Ok((path, 0));
        }

        let _file = crate::measure::start("file").bytes(entry.size);
        let (body, received) = if catalog.storage_config()?.kind == Some(StorageKind::Files)
            && let Some(local) = catalog.stage_download_body(entry)?
        {
            (local, 0)
        } else {
            self.fetch_with_mode(catalog, peer, entry, allow_parts)
                .await?
        };
        let path = catalog
            .materialize(peer, entry, &self.state, Some(body))?
            .context("downloaded file was not saved to the cache")?;
        Ok((path, received))
    }

    // Explorer consumes a temporary file without publishing a local copy.
    async fn fetch_body(
        &self,
        catalog: &mut Catalog,
        peer: network::Peer,
        entry: &catalog::FileEntry,
    ) -> Result<(tempfile::NamedTempFile, u64)> {
        self.fetch_with_mode(catalog, peer, entry, true).await
    }

    async fn fetch_with_mode(
        &self,
        catalog: &mut Catalog,
        peer: network::Peer,
        entry: &catalog::FileEntry,
        allow_parts: bool,
    ) -> Result<(tempfile::NamedTempFile, u64)> {
        let (replica, basis) = catalog.download_sources(peer, entry)?;
        let mut cached = if catalog.storage_config()?.options.block_store {
            blocks::cached(&self.state, entry)
                .unwrap_or(None)
                .map(|f| (f, 0))
        } else {
            None
        };
        if cached.is_none()
            && let Some(replica) = replica
        {
            let client = self.replica_client(peer, replica)?;
            if allow_parts
                && peer.share.is_some()
                && catalog.storage_config()?.options.block_store
                && network::parts::supported(entry)
            {
                let hosts = self.received_hosts(catalog, peer)?;
                match client.download_parts(entry, &hosts).await {
                    Ok(result) => cached = Some(result),
                    Err(error) => {
                        eprintln!("Block download unavailable, trying file transfer: {error:#}")
                    }
                }
            }
            let mut explored = BTreeSet::new();
            while cached.is_none()
                && explored.len() < peer::MAX_ROUTES
                && let Some(candidate) = client
                    .candidates()?
                    .into_iter()
                    .find(|candidate| !explored.contains(&candidate.id))
            {
                explored.insert(candidate.id);
                if let Ok(body) = client.file(candidate, entry, basis.clone()).await {
                    cached = Some(body);
                    break;
                }
            }
        }
        let (body, received) = match cached {
            Some(body) => body,
            None if peer.is_repository() => return Err(folder::MissingBody.into()),
            None => {
                network::fetch_file(
                    Catalog::open(&self.identity_state)?.identity()?,
                    peer,
                    &self.received_hosts(catalog, peer)?,
                    entry,
                    &self.state,
                    &self.direct_peers,
                    basis,
                )
                .await?
            }
        };
        Ok((body, received))
    }

    pub fn preview(&self, path: &str) -> Result<Preview> {
        let (_, entry) = Catalog::open(&self.state)?.lookup(path)?;
        let hash = entry
            .preview_hash
            .context("the index has no thumbnail for this file")?;
        let jpeg = thumbnail::read(&self.state, &hash)
            .context("local thumbnail is missing or damaged; sync again")?;
        Ok(Preview {
            path: thumbnail::path(&self.state, &hash)?,
            jpeg,
        })
    }

    pub fn release(&self, path: &str) -> Result<u64> {
        Catalog::open(&self.state)?.release(path, &self.state)
    }

    pub fn index_sizes(&self) -> Result<[u64; 2]> {
        let catalog =
            fs::metadata(self.state.join("index.sqlite3")).map_or(0, |metadata| metadata.len());
        let mut previews = 0;
        match fs::read_dir(self.state.join("previews")) {
            Ok(files) => {
                for file in files {
                    let metadata = file?.metadata()?;
                    if metadata.is_file() {
                        previews += metadata.len();
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("read thumbnail cache sizes"),
        }
        Ok([catalog, previews])
    }

    pub async fn start_share(
        &self,
        directory: &Path,
        bind: SocketAddr,
        allowed: &[String],
    ) -> Result<PublishedShare> {
        ensure!(
            !allowed.is_empty(),
            "authorize at least one receiver device ID"
        );
        ensure!(
            !bind.ip().is_unspecified(),
            "use a specific IP address for publishing"
        );
        let allowed = allowed
            .iter()
            .map(|id| id.trim().parse::<EndpointId>())
            .collect::<Result<Vec<_>, _>>()
            .context("invalid authorized receiver device ID")?;
        self.publish(directory, bind, Some(allowed)).await
    }

    pub async fn create_share(&self, directory: &Path, bind: SocketAddr) -> Result<PublishedShare> {
        self.publish(directory, bind, None).await
    }

    async fn publish(
        &self,
        directory: &Path,
        bind: SocketAddr,
        allowed: Option<Vec<EndpointId>>,
    ) -> Result<PublishedShare> {
        let state = self.state.clone();
        let identity_state = self.identity_state.clone();
        let directory = directory.to_owned();
        let (directory, root, share, identity, allowed, predefined_hosts) =
            tokio::task::spawn_blocking(move || {
                let root = directory
                    .canonicalize()
                    .context("resolve shared directory")?;
                ensure!(
                    !state.starts_with(&root),
                    "state must be outside the shared directory"
                );
                let catalog = Catalog::open(&state)?;
                let identity = Catalog::open(&identity_state)?.identity()?;
                ensure!(
                    !allowed
                        .as_ref()
                        .is_some_and(|allowed| allowed.contains(&identity.public())),
                    "authorize a different device ID"
                );
                let share = Share::scan(&root, &state)?;
                let predefined_hosts =
                    catalog.predefined_hosts("published", root.as_os_str().as_encoded_bytes())?;
                Ok::<_, anyhow::Error>((
                    directory,
                    root,
                    share,
                    identity,
                    allowed,
                    predefined_hosts,
                ))
            })
            .await
            .context("scan the shared folder")??;
        let index = share.snapshot();
        let files = index.len();
        let entries = index
            .into_iter()
            .map(|entry| FileStatus {
                path: entry.path,
                content_hash: entry.hash,
                size: entry.size,
                modified_ms: entry
                    .times
                    .as_ref()
                    .and_then(|times| times.modified?.unix_millis()),
                created_ms: entry
                    .times
                    .as_ref()
                    .and_then(|times| times.created?.unix_millis()),
                local: true,
                has_preview: false,
                dimensions: None,
                pinned: false,
                expires_ms: None,
                holders: Vec::new(),
            })
            .collect();
        let uses_codes = allowed.is_none();
        let (allowed_ids, access) = match allowed {
            Some(allowed) => (
                allowed.iter().map(ToString::to_string).collect(),
                network::ShareAccess::Devices(allowed),
            ),
            None => (
                Catalog::open(&self.state)?.share_members(root.as_os_str().as_encoded_bytes())?,
                network::ShareAccess::Codes {
                    state: self.state.clone(),
                    folder: root.clone(),
                },
            ),
        };
        let namespace =
            *blake3::keyed_hash(&identity.to_bytes(), root.as_os_str().as_encoded_bytes())
                .as_bytes();
        let running = network::start_share(
            identity,
            bind,
            access,
            share,
            self.direct_peers.clone(),
            self.state.clone(),
            namespace,
        )
        .await?;
        let info = ShareInfo {
            backup_deleted: true,
            directory,
            pairing: running.peer.to_string(),
            listen_addr: running.bound,
            files,
            entries,
            allowed: allowed_ids,
            directories: Vec::new(),
            sync_mode: SyncMode::Full,
            member_names: BTreeMap::new(),
            inventory_times: BTreeMap::new(),
            predefined_hosts,
            share_id: presence::share_label(namespace),
        };
        Ok(PublishedShare {
            info,
            running,
            state: self.state.clone(),
            host_folder: root,
            uses_codes,
        })
    }
}

#[cfg(test)]
mod perf_matrix;
