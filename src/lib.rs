mod catalog;
mod delta;
mod folder;
mod hosts;
mod network;
mod peer;
mod presence;
mod share_code;
mod thumbnail;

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
pub use folder::FolderReplica;
use iroh::EndpointId;
pub use presence::{SharedConnection, SharedConnectionEvent};
use serde::Serialize;
pub use share_code::ShareCodeKind;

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
    announcements: tokio::task::JoinHandle<()>,
    subscriptions: tokio::task::JoinHandle<()>,
}

impl PeerNode {
    pub fn pairing(&self) -> String {
        self.peer.to_string()
    }

    pub fn bound(&self) -> SocketAddr {
        self.running.as_ref().expect("running peer node").bound
    }

    pub async fn stop(mut self) -> Result<()> {
        self.announcements.abort();
        self.subscriptions.abort();
        self.running.take().expect("running peer node").stop().await
    }
}

impl Drop for PeerNode {
    fn drop(&mut self) {
        self.announcements.abort();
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
    pub predefined_hosts: Vec<String>,
    pub peers: Vec<String>,
    pub share_id: Option<String>,
    pub publisher_name: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct FileStatus {
    pub path: String,
    pub content_hash: String,
    pub size: u64,
    pub local: bool,
    pub has_preview: bool,
}

pub struct Preview {
    pub path: PathBuf,
    pub jpeg: Vec<u8>,
}

#[derive(Serialize)]
pub struct FolderSyncReport {
    pub files: usize,
    /// Bytes received as file data, excluding protocol framing and thumbnails.
    pub downloaded_bytes: u64,
}

#[derive(Clone, Serialize)]
pub struct ShareInfo {
    pub directory: PathBuf,
    pub pairing: String,
    pub listen_addr: SocketAddr,
    pub files: usize,
    pub entries: Vec<FileStatus>,
    pub allowed: Vec<String>,
    pub predefined_hosts: Vec<String>,
    pub share_id: String,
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
    router: network::Router,
    state: PathBuf,
    subscriptions: tokio::task::JoinHandle<()>,
    announcements: tokio::task::JoinHandle<()>,
}

impl Drop for ReplicaRegistration {
    fn drop(&mut self) {
        self.router.replicas.write().unwrap().remove(&self.state);
        self.subscriptions.abort();
        self.announcements.abort();
    }
}

pub struct HostedShare {
    directory: PathBuf,
    state: PathBuf,
    namespace: peer::ShareId,
    origin: Arc<network::Origin>,
    receiver: Receiver,
}

impl HostedShare {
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
        let origin = self.origin.clone();
        tokio::task::spawn_blocking(move || origin.share.refresh(std::time::Instant::now(), force))
            .await??;
        Ok(())
    }

    pub async fn info(&self) -> Result<ShareInfo> {
        let pairing = self.pairing();
        let (origin, state, directory, share_id) = (
            self.origin.clone(),
            self.state.clone(),
            self.directory.clone(),
            self.id(),
        );
        tokio::task::spawn_blocking(move || {
            let entries: Vec<_> = origin
                .share
                .snapshot()
                .into_iter()
                .map(|entry| FileStatus {
                    path: entry.path,
                    content_hash: entry.hash,
                    size: entry.size,
                    local: true,
                    has_preview: false,
                })
                .collect();
            let allowed =
                Catalog::open(&state)?.share_members(directory.as_os_str().as_encoded_bytes())?;
            let (pairing, listen_addr) = pairing.map_or_else(
                |_| (String::new(), SocketAddr::from(([0, 0, 0, 0], 0))),
                |pairing| (pairing.to_string(), pairing.addr),
            );
            Ok(ShareInfo {
                directory,
                share_id,
                pairing,
                listen_addr,
                files: entries.len(),
                entries,
                allowed,
                predefined_hosts: Vec::new(),
            })
        })
        .await?
    }

    pub async fn share_code(&self, kind: ShareCodeKind) -> Result<String> {
        let pairing = self.pairing()?;
        let alternatives = self
            .receiver
            .listen_address()
            .context("device listener is offline")?
            .alternatives;
        let (state, directory) = (self.state.clone(), self.directory.clone());
        let token = tokio::task::spawn_blocking(move || {
            Catalog::open(&state)?.share_code(directory.as_os_str().as_encoded_bytes(), kind)
        })
        .await??;
        share_code::encode(pairing, alternatives, token)
    }
}

impl Drop for HostedShare {
    fn drop(&mut self) {
        self.receiver
            .router
            .origins
            .write()
            .unwrap()
            .remove(&self.namespace);
    }
}

impl Receiver {
    pub fn open(state: &Path) -> Result<Self> {
        fs::create_dir_all(state)
            .with_context(|| format!("create state at {}", state.display()))?;
        let state = state.canonicalize().context("resolve state directory")?;
        let router = network::Router::default();
        router.replicas.write().unwrap().insert(state.clone());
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

    pub fn set_device_name(&self, name: String) {
        *self.router.device_name.write().unwrap() = Some(name);
    }

    pub fn folder_id(&self, connection: &str) -> Result<String> {
        let connection = connection.trim();
        let peer = if let Some(code) = share_code::decode(connection)? {
            code.peer
        } else {
            self.parse_pairing(connection.lines().next().unwrap_or_default())?
        };
        Ok(peer
            .share
            .map_or_else(|| peer.to_string(), presence::share_label))
    }

    fn parse_pairing(&self, pairing: &str) -> Result<network::Peer> {
        if pairing.contains('@') {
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
        let state = folder::metadata_directory(directory)?;
        let mut receiver = self.clone();
        receiver.state = state;
        Ok(receiver)
    }

    pub fn serve_folder(&self) -> ReplicaRegistration {
        self.router
            .replicas
            .write()
            .unwrap()
            .insert(self.state.clone());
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
        let subscriptions = tokio::spawn(receiver.clone().subscribe_presence());
        let announcements = tokio::spawn(async move {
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
            announcements,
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
                    active.remove(&id);
                    retry_at.insert(id, tokio::time::Instant::now() + Duration::from_secs(5));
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
            let current = (client.replica.ticket.share, targets.clone());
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
                if member && member_links >= 2 {
                    continue;
                }
                if retry_at
                    .get(&peer.id)
                    .is_none_or(|retry| *retry <= tokio::time::Instant::now())
                    && active.insert(peer.id)
                {
                    member_links += usize::from(member);
                    let (identity, ticket, group) = (
                        client.identity.clone(),
                        client.replica.ticket.clone(),
                        group.clone(),
                    );
                    links.spawn(async move {
                        let _ =
                            network::follow_presence(identity, peer, hosts, ticket, group).await;
                        peer.id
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
            self.refresh_index(origin, true, None, None, false).await?;
        }
        Ok(())
    }

    async fn announce_peer(&self, offset: usize) -> Result<()> {
        let catalog = Catalog::open(&self.state)?;
        if let Some((origin, replica)) = catalog.replica_owner()? {
            let hosts = self.received_hosts(&catalog, origin)?;
            let client = self.replica_client(origin, replica)?;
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
        let (peer, mut entries) = self.sync_connection(connection, hosts, false).await?;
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
            files: entries.len(),
            downloaded_bytes,
        })
    }

    async fn sync_connection(
        &self,
        connection: &str,
        host_override: Option<&[String]>,
        force: bool,
    ) -> Result<(network::Peer, Vec<catalog::FileEntry>)> {
        let connection = connection.trim();
        let (peer, mut hosts, token) = if let Some(code) = share_code::decode(connection)? {
            (code.peer, code.hosts, Some(code.token))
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
        let entries = self
            .refresh_index(
                peer,
                false,
                save_hosts.then_some(hosts.as_slice()),
                token,
                force,
            )
            .await?;
        Ok((peer, entries))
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
    ) -> Result<Vec<catalog::FileEntry>> {
        // 串行化同一状态目录的索引同步，包括其他进程。缩略图从检查缓存到
        // 提交索引之间，不能被另一轮同步的垃圾回收删除。
        let state = self.state.clone();
        let _sync_lock = tokio::task::spawn_blocking(move || Catalog::lock_sync(&state)).await??;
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
        let origin = network::fetch_index(
            Catalog::open(&self.identity_state)?.identity()?,
            peer,
            &predefined_hosts,
            network::IndexOptions { token, force },
            &self.state,
            &self.direct_peers,
            self.listen_address(),
        )
        .await;
        let mut fetched = match (origin, previous.clone()) {
            (Ok(fetched), _) => fetched,
            (Err(error), None) => return Err(error),
            (Err(error), Some(replica)) => {
                let client = self.replica_client(peer, replica)?;
                let mut explored = BTreeSet::new();
                let mut best: Option<network::FetchedIndex> = None;
                while explored.len() < peer::MAX_ROUTES
                    && let Some(candidate) = client
                        .candidates()?
                        .into_iter()
                        .find(|candidate| !explored.contains(&candidate.id))
                {
                    explored.insert(candidate.id);
                    if let Ok(index) = client.index(candidate).await
                        && best
                            .as_ref()
                            .and_then(|index| index.replica.as_ref())
                            .is_none_or(|best| {
                                index.replica.as_ref().is_some_and(|replica| {
                                    replica.stamp.revision > best.stamp.revision
                                })
                            })
                    {
                        best = Some(index);
                    }
                }
                best.ok_or(error)?
            }
        };
        if fetched.replica.is_none()
            && let Some(previous) = previous
        {
            // Keep the exact signed copy even when an older origin omits peer enrollment.
            if peer::digest(&fetched.entries)? == previous.stamp.digest {
                fetched.replica = Some(previous);
            }
        }
        catalog.save_index(
            peer,
            &fetched.entries,
            host_override,
            fetched.replica.as_ref(),
        )?;
        if let Err(error) = catalog.collect_garbage(&self.state) {
            eprintln!("Cache cleanup skipped: {error:#}");
        }
        Ok(fetched.entries)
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
                self.refresh_index(peer, true, None, None, false).await?;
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
        if let Some(path) = catalog.materialize(peer, entry, &self.state, None)? {
            return Ok((path, 0));
        }

        let (replica, basis) = catalog.download_sources(peer, entry)?;
        let mut cached = None;
        if let Some(replica) = replica {
            let client = self.replica_client(peer, replica)?;
            let mut explored = BTreeSet::new();
            while explored.len() < peer::MAX_ROUTES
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
        let path = catalog
            .materialize(peer, entry, &self.state, Some(body))?
            .context("downloaded file was not saved to the cache")?;
        Ok((path, received))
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
                local: true,
                has_preview: false,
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
            directory,
            pairing: running.peer.to_string(),
            listen_addr: running.bound,
            files,
            entries,
            allowed: allowed_ids,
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
