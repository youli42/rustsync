use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey,
    endpoint::{Connection, RecvStream, SendStream, presets},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    sync::{broadcast, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

use crate::{
    ShareCodeKind, SyncMode,
    catalog::{Catalog, CatalogLock, Copies, FileEntry, Reports, Share},
    delta, hosts,
    peer::{self, Addresses, Announcement, Replica, Route, ShareId, Stamp, Ticket},
    presence::{self, Group, Report},
    thumbnail,
    transfer::{Transfer, Transfers},
};
use tokio_stream::StreamExt;

mod changeset;
pub(crate) mod discovery;
mod image_index;
pub(crate) mod invite;
pub(crate) mod parts;
mod polling;
pub(crate) use polling::reconnect_delay;
pub(crate) mod ranges;
mod transport;
pub(crate) use transport::{bind_endpoint, follow_presence};
use transport::{connect, endpoint, routed_dial, serve_presence, start_listener};
#[cfg(test)]
mod mesh_tests;

const PROTOCOL: &[u8] = b"rustsync/2";
const REQUEST_LIMIT: usize = 16 * 1024;
const RESPONSE_LIMIT: usize = 16 * 1024 * 1024;
const PREVIEW_BATCH: usize = 16;
/// 索引按批发送，单帧不再受 16MB 上限约束。
const INDEX_BATCH: usize = 1024;
/// 接收端愿意保存的索引上限；防止对端无限推送把内存吃光。
const INDEX_MAX_ENTRIES: usize = 2_000_000;
const INDEX_MAX_BYTES: usize = 512 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// 索引请求可能触发一次全目录扫描，给客户端留更长的等待时间。
const INDEX_TIMEOUT: Duration = Duration::from_secs(60);
const TRANSFER_CHUNK: usize = 64 * 1024;

#[cfg(test)]
static TEST_TRANSFER_IDLE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Clone, Default)]
pub(crate) struct DirectPeers {
    direct: watch::Sender<BTreeMap<String, usize>>,
    pub presence: presence::Hub,
    pub transfers: Transfers,
    pub device_name: Arc<RwLock<Option<String>>>,
    pub persistent_tracking: Arc<std::sync::atomic::AtomicBool>,
    reverse: Arc<ReverseLinks>,
    pub(crate) polls: polling::Pool,
    listener: Arc<RwLock<Option<Endpoint>>>,
    advertised: Arc<RwLock<Option<Addresses>>>,
    #[cfg(test)]
    allowed: Arc<RwLock<Option<BTreeSet<EndpointId>>>>,
    #[cfg(test)]
    defer_mesh: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    mesh_bind_gate: Option<tokio::sync::mpsc::UnboundedSender<oneshot::Sender<()>>>,
    #[cfg(test)]
    discovery_override: Arc<RwLock<Option<Vec<Route>>>>,
}

type ReverseKey = (ShareId, EndpointId);
type ReverseLinks = std::sync::Mutex<BTreeMap<ReverseKey, Connection>>;

struct ReverseLink {
    peers: DirectPeers,
    key: ReverseKey,
    id: usize,
}

impl Drop for ReverseLink {
    fn drop(&mut self) {
        let mut links = self.peers.reverse.lock().unwrap();
        if links
            .get(&self.key)
            .is_some_and(|conn| conn.stable_id() == self.id)
        {
            links.remove(&self.key);
        }
    }
}

impl DirectPeers {
    pub(crate) fn watch(&self) -> watch::Receiver<BTreeMap<String, usize>> {
        self.direct.subscribe()
    }

    fn offer_reverse(&self, share: ShareId, conn: &Connection) -> ReverseLink {
        let key = (share, conn.remote_id());
        self.reverse.lock().unwrap().insert(key, conn.clone());
        ReverseLink {
            peers: self.clone(),
            key,
            id: conn.stable_id(),
        }
    }

    fn reverse_connection(&self, share: ShareId, member: EndpointId) -> Option<Connection> {
        self.reverse.lock().unwrap().get(&(share, member)).cloned()
    }

    fn track_presence(
        &self,
        group: &Group,
        id: EndpointId,
    ) -> Option<(DirectConnection, presence::Tracking)> {
        self.persistent_tracking
            .load(std::sync::atomic::Ordering::Relaxed)
            .then(|| (self.track(id), group.track(id)))
    }

    fn announcement(
        &self,
        identity: &SecretKey,
        origin: EndpointId,
        addr: Addresses,
    ) -> Result<Announcement> {
        let name = self.device_name.read().unwrap();
        Announcement::new(identity, origin, addr, name.as_deref())
    }

    fn track(&self, id: EndpointId) -> DirectConnection {
        let id = id.to_string();
        self.direct.send_if_modified(|peers| {
            let connections = peers.entry(id.clone()).or_default();
            *connections += 1;
            *connections == 1
        });
        DirectConnection {
            peers: self.clone(),
            id,
        }
    }
}

struct DirectConnection {
    peers: DirectPeers,
    id: String,
}

impl Drop for DirectConnection {
    fn drop(&mut self) {
        self.peers.direct.send_if_modified(|peers| {
            let connections = peers.get_mut(&self.id).expect("tracked connection");
            *connections -= 1;
            if *connections == 0 {
                peers.remove(&self.id);
                return true;
            }
            false
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Peer {
    pub id: EndpointId,
    pub addr: SocketAddr,
    pub share: Option<ShareId>,
}

impl Peer {
    // In a peer repository the share ID is its verification key. There is
    // no privileged device or network address in the persistent pairing.
    pub fn repository(id: EndpointId) -> Self {
        Self {
            id,
            addr: ([0, 0, 0, 0], 0).into(),
            share: Some(*id.as_bytes()),
        }
    }

    pub fn is_repository(self) -> bool {
        self.share.as_ref() == Some(self.id.as_bytes())
    }

    pub fn folder_id(&self) -> String {
        self.share
            .map_or_else(|| self.to_string(), presence::share_label)
    }
}

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_repository() {
            return write!(f, "rs3-{}", self.id);
        }
        write!(f, "{}@{}", self.id, self.addr)?;
        if let Some(share) = self.share {
            write!(f, "/{}", blake3::Hash::from_bytes(share))?;
        }
        Ok(())
    }
}

impl FromStr for Peer {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        if let Some(key) = s.strip_prefix("rs3-") {
            return Ok(Self::repository(key.parse()?));
        }
        let (id, addr) = s.split_once('@').context("expected device-id@ip:port")?;
        let (addr, share) = match addr.split_once('/') {
            Some((addr, share)) => (addr, Some(*blake3::Hash::from_hex(share)?.as_bytes())),
            None => (addr, None),
        };
        let addr: SocketAddr = addr.parse().context("invalid peer socket address")?;
        ensure!(
            !addr.ip().is_unspecified() && addr.port() != 0,
            "peer needs a reachable IP and port"
        );
        let peer = Self {
            id: id.parse().context("invalid device ID")?,
            addr,
            share,
        };
        ensure!(
            !peer.is_repository(),
            "repository IDs have no device address"
        );
        Ok(peer)
    }
}

/// 发布端上的内容和本地索引不一致；接收端据此自动重新取索引再试一次。
#[derive(Debug)]
pub(crate) struct StaleFile;

impl fmt::Display for StaleFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the publisher copy changed since it was indexed")
    }
}

impl std::error::Error for StaleFile {}

#[derive(Serialize, Deserialize)]
enum Request {
    BlockBatch {
        version: u8,
        files: Vec<(String, String, u64)>,
    },
    Changes,
    RepositoryChanges([u8; 32]),
    VerifyCopy {
        path: String,
        hash: String,
    },
    Redeem {
        share: ShareId,
        #[serde(flatten)]
        credential: crate::share_code::Credential,
    },
    Present(Ticket),
    Select {
        share: ShareId,
    },
    Join {
        token: [u8; 32],
    },
    Index,
    ForceIndex,
    Inventory,
    LocalCopies,
    Hold {
        path: String,
        hash: String,
        hold: bool,
    },
    Upload {
        #[serde(default)]
        blocks: bool,
        entry: FileEntry,
        expected: Option<String>,
    },
    Delete {
        path: String,
        digest: String,
    },
    Rename {
        path: String,
        destination: String,
    },
    Register {
        announcement: Option<Announcement>,
    },
    PeerHello {
        ticket: Ticket,
        announcement: Option<Announcement>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        compare_changes: bool,
        #[serde(default)]
        directories: bool,
    },
    WatchPresence {
        #[serde(default)]
        mesh: bool,
        ticket: Ticket,
        #[serde(default)]
        fast_heartbeat: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reverse: bool,
    },
    Invite {
        ticket: Ticket,
        kind: ShareCodeKind,
    },
    File {
        path: String,
        hash: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        adaptive: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        blocks: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<ranges::Window>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        delta: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
    },
    Previews(Vec<String>),
    ImageIndex(Vec<image_index::Query>),
}

#[derive(Serialize, Deserialize)]
enum Response {
    BlockBatch {
        version: u8,
    },
    CompareChanges {
        grouped: bool,
    },
    BlockPlan,
    ReadWindow,
    Changes,
    Delegated(Replica),
    Admitted([u8; 32]),
    Selected,
    Joined,
    Stored,
    Copies(Copies),
    CopyChunks(usize),
    Conflict,
    Invitation {
        token: [u8; 32],
        mode: SyncMode,
    },
    /// 后面跟若干批文件和一条空帧作为结束标记。
    Index,
    PeerIndex(Stamp),
    Registered {
        replica: Replica,
        routes: Vec<Route>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_name: Option<String>,
    },
    Members(Vec<Route>),
    PresenceReady,
    FastPresenceReady,
    MeshReady,
    File,
    Range(u64),
    Delta,
    Previews,
    ImageIndex(Vec<image_index::Details>),
    /// 请求的版本已经不在发布端索引里，接收端应刷新索引后重试。
    Stale,
    Error(String),
}

fn encode(value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    let data = serde_json::to_vec(value)?;
    ensure!(
        data.len() <= limit,
        "message exceeds the {limit}-byte protocol limit"
    );
    Ok(data)
}

async fn write_frame(send: &mut SendStream, data: &[u8]) -> Result<()> {
    timeout(IO_TIMEOUT, async {
        send.write_u32(u32::try_from(data.len())?).await?;
        send.write_all(data).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("sending protocol message timed out")??;
    Ok(())
}

async fn read_payload_within(
    recv: &mut RecvStream,
    limit: usize,
    wait: Duration,
) -> Result<Vec<u8>> {
    // Large index frames may advance slowly. Bound both idle time and total
    // frame time, retaining the original deadline for small control messages.
    let total = if limit >= RESPONSE_LIMIT {
        wait.max(INDEX_TIMEOUT)
    } else {
        wait
    };
    timeout(total, async {
        let len = timeout(wait, recv.read_u32())
            .await
            .context("message header timed out")?? as usize;
        ensure!(
            len <= limit,
            "message exceeds the {limit}-byte protocol limit"
        );
        let mut data = vec![0; len];
        for chunk in data.chunks_mut(64 * 1024) {
            timeout(wait, recv.read_exact(chunk))
                .await
                .context("message payload stalled")??;
        }
        Ok(data)
    })
    .await
    .context("receiving protocol message timed out")?
}

async fn read_payload(recv: &mut RecvStream, limit: usize) -> Result<Vec<u8>> {
    read_payload_within(recv, limit, IO_TIMEOUT).await
}

async fn read_frame_within<T: DeserializeOwned>(
    recv: &mut RecvStream,
    limit: usize,
    wait: Duration,
) -> Result<T> {
    Ok(serde_json::from_slice(
        &read_payload_within(recv, limit, wait).await?,
    )?)
}

async fn read_frame<T: DeserializeOwned>(recv: &mut RecvStream, limit: usize) -> Result<T> {
    read_frame_within(recv, limit, IO_TIMEOUT).await
}

pub(crate) struct RunningShare {
    pub peer: Peer,
    pub bound: SocketAddr,
    pub local_hosts: Vec<String>,
    shutdown: oneshot::Sender<()>,
    worker: JoinHandle<()>,
}

impl RunningShare {
    pub async fn stop(self) -> Result<()> {
        let _ = self.shutdown.send(());
        self.worker.await.context("stop publishing task")?;
        Ok(())
    }
}

pub(crate) enum ShareAccess {
    Devices(Vec<EndpointId>),
    Codes { state: PathBuf, folder: PathBuf },
}

impl ShareAccess {
    async fn permits(&self, device: EndpointId, token: Option<[u8; 32]>) -> Result<bool> {
        match self {
            Self::Devices(allowed) => Ok(token.is_none() && allowed.contains(&device)),
            Self::Codes { state, folder } => {
                let (state, folder) = (state.clone(), folder.clone());
                tokio::task::spawn_blocking(move || {
                    let mut catalog = Catalog::open(&state)?;
                    let folder = folder.as_os_str().as_encoded_bytes();
                    let device = device.to_string();
                    match token {
                        Some(token) => catalog.authorize_share_code(folder, &token, &device),
                        None => catalog.share_member(folder, &device),
                    }
                })
                .await?
            }
        }
    }
}

pub(crate) async fn start_share(
    identity: SecretKey,
    bind: SocketAddr,
    access: ShareAccess,
    share: Share,
    direct_peers: DirectPeers,
    state: PathBuf,
    namespace: ShareId,
) -> Result<RunningShare> {
    let origin = Origin::new(
        identity.clone(),
        access,
        share,
        &direct_peers,
        state,
        namespace,
    )?;
    start_listener(
        identity,
        bind,
        Service::Origin(Arc::new(origin)),
        direct_peers,
    )
    .await
}

pub(crate) async fn start_replica(
    identity: SecretKey,
    bind: SocketAddr,
    router: Router,
    direct_peers: DirectPeers,
) -> Result<RunningShare> {
    start_listener(identity, bind, Service::Router(router), direct_peers).await
}

#[derive(Clone, Default)]
pub(crate) struct Router {
    pub identity_state: PathBuf,
    pub origins: Arc<RwLock<BTreeMap<ShareId, Arc<Origin>>>>,
    pub replicas: Arc<RwLock<BTreeMap<PathBuf, discovery::Registration>>>,
}

pub(crate) struct Origin {
    pub share: Share,
    access: ShareAccess,
    state: PathBuf,
    namespace: ShareId,
    identity: SecretKey,
    presence: Group,
    stopped: watch::Sender<bool>,
    inventories: std::sync::Mutex<BTreeMap<EndpointId, Inventory>>,
}

struct Inventory {
    updated: std::time::Instant,
    files: BTreeMap<String, String>,
}

impl Origin {
    pub fn stop(&self) {
        self.stopped.send_replace(true);
    }

    async fn stopped(&self) {
        let mut rx = self.stopped.subscribe();
        let _ = rx.wait_for(|value| *value).await;
    }

    pub fn has_release_peer(&self, peers: &DirectPeers) -> bool {
        !peers
            .persistent_tracking
            .load(std::sync::atomic::Ordering::Relaxed)
            || !self.presence.connected().is_empty()
    }

    pub fn copies(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        let mut members = self.inventories.lock().unwrap();
        members.retain(|_, report| report.updated.elapsed() < Duration::from_secs(60));
        members
            .iter()
            .map(|(peer, report)| (peer.to_string(), report.files.clone()))
            .collect()
    }

    pub fn writable_directory(&self) -> Result<&Path> {
        let ShareAccess::Codes { folder, .. } = &self.access else {
            bail!("this share does not accept writes")
        };
        ensure!(
            self.state.parent() == Some(folder),
            "this share does not accept writes"
        );
        Ok(folder)
    }

    pub async fn lock(&self) -> Result<CatalogLock> {
        let state = self.state.clone();
        let namespace = self.namespace;
        tokio::task::spawn_blocking(move || Catalog::lock_origin(&state, namespace)).await?
    }

    pub async fn delete(&self, path: &str, digest: &str) -> Result<()> {
        crate::catalog::validate_path(path)?;
        let folder = self.writable_directory()?;
        let _guard = self.lock().await?;
        let root = cap_std::fs::Dir::open_ambient_dir(folder, cap_std::ambient_authority())?;
        let catalog = Catalog::open(&self.state)?;
        let offloaded = catalog.evicted()?;
        let prefix = format!("{path}/");
        let files: BTreeMap<_, _> = self
            .share
            .snapshot()
            .into_iter()
            .filter(|entry| entry.path == path || entry.path.starts_with(&prefix))
            .map(|entry| (entry.path, entry.hash))
            .collect();
        ensure!(
            crate::folder::deletion_digest(path, &files)? == digest,
            "文件列表已变更，请刷新后重新确认"
        );
        for (key, hash) in &files {
            let current = crate::folder::hash_file(&root, key)?;
            ensure!(
                current.as_ref() == Some(hash)
                    || (current.is_none()
                        && offloaded
                            .get(key)
                            .is_some_and(|(entry, _)| &entry.hash == hash)),
                "文件已变更，请刷新后重新确认"
            );
        }
        let backup = catalog.backup_deleted()?;
        for (key, hash) in files {
            if let Some((entry, holder)) = offloaded.get(&key) {
                catalog.finish_restore(entry, *holder)?;
                if root
                    .symlink_metadata(&key)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    continue;
                }
            }
            ensure!(
                crate::folder::hash_file(&root, &key)?.as_ref() == Some(&hash),
                "文件已变更"
            );
            crate::folder::remove_copy(&root, &self.state, &key, &hash, backup)?;
        }
        self.share.refresh_since(std::time::Instant::now())?;
        Ok(())
    }

    pub async fn rename(&self, path: &str, destination: &str) -> Result<()> {
        crate::catalog::validate_path(path)?;
        crate::catalog::validate_path(destination)?;
        ensure!(
            Path::new(path).parent() == Path::new(destination).parent(),
            "rename must stay in the same folder"
        );
        let folder = self.writable_directory()?;
        let _guard = self.lock().await?;
        let prefix = format!("{path}/");
        ensure!(
            !Catalog::open(&self.state)?
                .evicted()?
                .keys()
                .any(|key| key == path || key.starts_with(&prefix)),
            "请先下载目录中仅在线的文件。"
        );
        let root = cap_std::fs::Dir::open_ambient_dir(folder, cap_std::ambient_authority())?;
        ensure!(
            root.canonicalize(path)? == Path::new(path),
            "invalid shared path"
        );
        ensure!(
            root.symlink_metadata(destination)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
            "a file or folder already uses that name"
        );
        crate::rename::move_new(&root, folder, path, destination)?;
        self.share.refresh_since(std::time::Instant::now())?;
        Ok(())
    }

    pub fn new(
        identity: SecretKey,
        access: ShareAccess,
        share: Share,
        direct_peers: &DirectPeers,
        state: PathBuf,
        namespace: ShareId,
    ) -> Result<Self> {
        let owner = identity.public();
        let ticket = Ticket::issue(&identity, namespace, owner)?;
        let presence = direct_peers
            .presence
            .group(owner, identity.clone(), ticket)?;
        Ok(Self {
            share,
            access,
            state,
            namespace,
            identity,
            presence,
            stopped: watch::Sender::default(),
            inventories: Default::default(),
        })
    }
}

enum Service {
    Origin(Arc<Origin>),
    Router(Router),
}

async fn handle_routed(
    conn: Connection,
    router: &Router,
    direct_peers: &DirectPeers,
    identity: &SecretKey,
    scope: Option<ShareId>,
) -> Result<()> {
    let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.accept_bi()).await??;
    let request = read_frame(&mut recv, REQUEST_LIMIT).await?;
    if let Some(scope) = scope {
        match &request {
            Request::Select { share } if *share == scope => {}
            Request::PeerHello { ticket, .. } if ticket.share == scope => {}
            _ => bail!("invalid mesh namespace"),
        }
    }
    if let Request::Select { share } = request {
        let origin = router.origins.read().unwrap().get(&share).cloned();
        let reply = if origin.is_some() {
            Response::Selected
        } else {
            Response::Error("share is not published".into())
        };
        write_frame(&mut send, &encode(&reply, RESPONSE_LIMIT)?).await?;
        send.finish()?;
        if let Some(origin) = origin {
            return handle_origin(conn, &origin, direct_peers, None).await;
        }
        return Ok(());
    }
    if scope.is_none()
        && !matches!(
            request,
            Request::PeerHello { .. } | Request::WatchPresence { .. } | Request::Redeem { .. }
        )
    {
        let candidates: Vec<_> = router.origins.read().unwrap().values().cloned().collect();
        let mut authorized = None;
        for origin in candidates {
            if origin.access.permits(conn.remote_id(), None).await? {
                if authorized.is_some() {
                    authorized = None;
                    break;
                }
                authorized = Some(origin);
            }
        }
        if let Some(origin) = authorized {
            return handle_origin(conn, &origin, direct_peers, Some((send, recv, request))).await;
        }
    }
    let state = match &request {
        Request::PeerHello {
            ticket: Ticket { share, .. },
            ..
        }
        | Request::WatchPresence {
            ticket: Ticket { share, .. },
            ..
        }
        | Request::Redeem { share, .. } => {
            // Subscribe while holding the registry lock, but do not keep the
            // sender alive. Unregistering a folder cancels its inbound sessions.
            let paths: Vec<_> = router
                .replicas
                .read()
                .unwrap()
                .iter()
                .map(|(path, registration)| {
                    (
                        path.clone(),
                        registration.active.subscribe(),
                        registration.verified.clone(),
                    )
                })
                .collect();
            paths.into_iter().find(|(state, _, _)| {
                Catalog::open(state)
                    .and_then(|catalog| catalog.replica_owner())
                    .is_ok_and(|current| {
                        current.is_some_and(|(_, replica)| replica.ticket.share == *share)
                    })
            })
        }
        _ => None,
    };
    if let Some((state, mut registration, verified)) = state {
        tokio::select! {
            biased;
            _=registration.changed()=>Ok(()),
            result=handle_replica(conn,&state,&router.identity_state,direct_peers,identity,verified,(send,recv,request))=>result,
        }
    } else {
        write_frame(
            &mut send,
            &encode(
                &Response::Error("share membership required".into()),
                RESPONSE_LIMIT,
            )?,
        )
        .await?;
        send.finish()?;
        Ok(())
    }
}

/// Serialize scans and revision assignment, including separate processes sharing the same state.
async fn signed_index(origin: Arc<Origin>, force: bool) -> Result<(Vec<FileEntry>, Stamp)> {
    tokio::task::spawn_blocking(move || {
        let _guard = Catalog::lock_origin(&origin.state, origin.namespace)?;
        origin.share.refresh(std::time::Instant::now(), force)?;
        let entries = origin.share.snapshot();
        let digest = peer::digest(&entries)?;
        let times = peer::times_digest(&entries)?;
        let mut version = blake3::Hasher::new();
        version.update(&digest);
        version.update(&times);
        let revision = Catalog::open(&origin.state)?
            .origin_revision(origin.namespace, *version.finalize().as_bytes())?;
        let mut stamp = Stamp::issue(&origin.identity, origin.namespace, revision, digest)?;
        stamp.sign_times(&origin.identity, origin.namespace, times)?;
        Ok((entries, stamp))
    })
    .await
    .context("refresh shared index")?
}

async fn store_upload(
    origin: &Arc<Origin>,
    peers: &DirectPeers,
    device: EndpointId,
    recv: &mut RecvStream,
    block_stream: Option<&mut SendStream>,
    entry: &FileEntry,
    expected: Option<&str>,
) -> Result<bool> {
    entry.validate()?;
    let folder = origin.writable_directory()?;
    let transfer = peers.transfers.start(
        &presence::share_label(origin.namespace),
        device,
        entry,
        false,
    );
    let mut downloaded = 0;
    let staged = if let Some(send) = block_stream {
        ensure!(
            Catalog::open(&origin.state)?
                .load_storage()?
                .options
                .block_store,
            "block storage disabled"
        );
        parts::receive_upload(send, recv, &origin.state, entry, &transfer).await?
    } else {
        receive_file(
            recv,
            entry,
            &origin.state,
            &mut downloaded,
            &transfer,
            ReceiveMode::Upload,
        )
        .await?
    };
    crate::folder::apply_times(staged.as_file(), entry)?;
    staged.as_file().sync_all()?;
    let _guard = origin.lock().await?;
    let root = cap_std::fs::Dir::open_ambient_dir(folder, cap_std::ambient_authority())?;
    let target = Path::new(&entry.path);
    if Catalog::open(&origin.state)?
        .evicted()?
        .contains_key(&entry.path)
    {
        return Ok(false);
    }
    let current = crate::folder::hash_file(&root, &entry.path)?;
    if current.as_deref() == Some(entry.hash.as_str()) {
        return Ok(true);
    }
    if current.as_deref() != expected
        || (current.is_none() && root.symlink_metadata(target).is_ok())
    {
        return Ok(false);
    }
    prepare_target(&root, target)?;
    let name = staged
        .path()
        .file_name()
        .context("missing staged file name")?;
    root.rename(Path::new(".RustSync").join(name), &root, target)?;
    origin.share.refresh_since(std::time::Instant::now())?;
    drop(_guard);
    transfer.complete();
    if thumbnail::supported(&entry.path) {
        let origin = origin.clone();
        let file = entry.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(err) = origin.share.generate_images(vec![file]) {
                eprintln!("Index uploaded image: {err:#}");
            }
        });
    }
    Ok(true)
}

pub(crate) fn prepare_target(root: &cap_std::fs::Dir, target: &Path) -> Result<()> {
    let mut current = PathBuf::new();
    if let Some(parent) = target.parent() {
        for component in parent.components() {
            current.push(component);
            match root.symlink_metadata(&current) {
                Ok(meta) => ensure!(
                    meta.is_dir() && root.canonicalize(&current)? == current,
                    "invalid shared parent"
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    root.create_dir(&current)?
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

async fn handle_origin(
    conn: Connection,
    origin: &Arc<Origin>,
    direct_peers: &DirectPeers,
    mut first: Option<(SendStream, RecvStream, Request)>,
) -> Result<()> {
    let device = conn.remote_id();
    let mut authorized = origin.access.permits(device, None).await?;
    let mut tracked = None;
    let mut last_stamp = None;
    loop {
        let (mut send, mut recv, request) = match first.take() {
            Some(stream) => stream,
            None => {
                let Ok(Ok((send, mut recv))) = timeout(IO_TIMEOUT, conn.accept_bi()).await else {
                    break;
                };
                let request = read_frame(&mut recv, REQUEST_LIMIT).await?;
                (send, recv, request)
            }
        };
        ensure!(!*origin.stopped.borrow(), "share stopped");
        let response = match request {
            Request::Present(ticket) => {
                ticket.verify(origin.identity.public(), origin.namespace, device)?;
                let folder = origin.writable_directory()?;
                Catalog::open(&origin.state)?
                    .admit_member(folder.as_os_str().as_encoded_bytes(), &device.to_string())?;
                authorized = true;
                Response::Joined
            }
            Request::Join { token } if conn.alpn() != presence::mesh::ALPN => {
                if origin.access.permits(device, Some(token)).await? {
                    authorized = true;
                    Response::Joined
                } else {
                    Response::Error("共享码无效、已过期或已被另一台设备使用。".into())
                }
            }
            Request::Inventory if authorized => {
                let files = read_index(recv)
                    .await?
                    .into_iter()
                    .map(|file| (file.path, file.hash))
                    .collect();
                let share = presence::share_label(origin.namespace);
                let catalog = Catalog::open(&origin.state)?;
                let member = device.to_string();
                let report = Reports {
                    copies: BTreeMap::from([(member.clone(), files)]),
                    times: BTreeMap::from([(member, crate::storage::now())]),
                };
                catalog.save_reports(&share, &report)?;
                // Keep the short live lease separate from the offline history used by the UI.
                origin.inventories.lock().unwrap().insert(
                    device,
                    Inventory {
                        updated: std::time::Instant::now(),
                        files: report.copies.into_values().next().unwrap(),
                    },
                );
                let mut reports = catalog.reports(&share)?;
                let evicted = catalog.evicted()?;
                let owner = origin.identity.public().to_string();
                reports.times.insert(owner.clone(), crate::storage::now());
                let current: BTreeMap<_, _> = origin
                    .share
                    .snapshot()
                    .into_iter()
                    .map(|file| (file.path, file.hash))
                    .collect();
                // Historical reports can contain deleted paths. Only disclose this index.
                for files in reports.copies.values_mut() {
                    files.retain(|path, hash| current.get(path) == Some(hash));
                }
                reports.copies.insert(
                    owner,
                    current
                        .into_iter()
                        .filter(|(path, _)| !evicted.contains_key(path))
                        .collect(),
                );
                send_reports(&mut send, reports).await?;
                continue;
            }
            Request::Upload {
                entry,
                expected,
                blocks,
            } if authorized => {
                match store_upload(
                    origin,
                    direct_peers,
                    device,
                    &mut recv,
                    blocks.then_some(&mut send),
                    &entry,
                    expected.as_deref(),
                )
                .await
                {
                    Ok(true) => Response::Stored,
                    Ok(false) => Response::Conflict,
                    Err(error) => Response::Error(format!("{error:#}")),
                }
            }
            Request::Delete { path, digest } if authorized => {
                match origin.delete(&path, &digest).await {
                    Ok(()) => Response::Stored,
                    Err(error) => Response::Error(format!("{error:#}")),
                }
            }
            Request::Rename { path, destination } if authorized => {
                match origin.rename(&path, &destination).await {
                    Ok(()) => Response::Stored,
                    Err(error) => Response::Error(format!("{error:#}")),
                }
            }
            Request::Invite { ticket, kind } if authorized => {
                ticket.verify(origin.identity.public(), origin.namespace, device)?;
                if let ShareAccess::Codes { state, folder } = &origin.access {
                    let state = state.clone();
                    let folder = folder.clone();
                    tokio::task::spawn_blocking(move || -> Result<Response> {
                        let mut catalog = Catalog::open(&state)?;
                        let token =
                            catalog.share_code(folder.as_os_str().as_encoded_bytes(), kind)?;
                        Ok(Response::Invitation {
                            token,
                            mode: catalog.sync_mode()?,
                        })
                    })
                    .await??
                } else {
                    Response::Error("该共享使用手动设备授权。".into())
                }
            }
            Request::WatchPresence {
                ticket,
                reverse,
                mesh,
                fast_heartbeat,
            } if authorized && conn.alpn() != presence::mesh::ALPN => {
                ticket.verify(origin.identity.public(), origin.namespace, device)?;
                let _link = reverse.then(|| direct_peers.offer_reverse(origin.namespace, &conn));
                let session = serve_presence(
                    send,
                    recv,
                    &origin.presence,
                    direct_peers,
                    &conn,
                    fast_heartbeat,
                    mesh,
                );
                let result = tokio::select! {_=origin.stopped()=>Ok(()),result=session=>result};
                // A stalled presence stream also invalidates pending reverse requests.
                conn.close(0u32.into(), b"presence ended");
                return result;
            }
            Request::Index | Request::ForceIndex if authorized => {
                if conn.alpn() != presence::mesh::ALPN {
                    tracked.get_or_insert_with(|| {
                        (direct_peers.track(device), origin.presence.track(device))
                    });
                }
                match signed_index(origin.clone(), matches!(request, Request::ForceIndex)).await {
                    Ok((entries, stamp)) => {
                        send_index(send, &entries, None).await?;
                        last_stamp = Some(stamp);
                        continue;
                    }
                    Err(error) => {
                        last_stamp = None;
                        // Do not send local paths or database diagnostics to the peer.
                        eprintln!("Signing folder index failed: {error:#}");
                        Response::Error(
                            "发布端生成文件索引失败，请检查该目录的访问权限和可用空间。".into(),
                        )
                    }
                }
            }
            Request::Register { announcement } if authorized => {
                let stamp = last_stamp
                    .as_ref()
                    .context("fetch an index before enrolling")?
                    .clone();
                register(
                    origin,
                    device,
                    stamp,
                    announcement,
                    direct_peers.device_name.read().unwrap().clone(),
                )?
            }
            Request::PeerHello {
                ticket,
                announcement,
                ..
            } if authorized => {
                ticket.verify(origin.identity.public(), origin.namespace, device)?;
                Response::Members(remember_announcement(
                    &origin.state,
                    origin.identity.public(),
                    ticket,
                    announcement,
                )?)
            }
            Request::ImageIndex(batch) if authorized => {
                image_index::serve(send, image_index::Source::Publisher(origin.clone()), batch)
                    .await?;
                continue;
            }
            request
            @ (Request::File { .. } | Request::Previews(_) | Request::BlockBatch { .. })
                if authorized =>
            {
                if conn.alpn() != presence::mesh::ALPN {
                    tracked.get_or_insert_with(|| {
                        (direct_peers.track(device), origin.presence.track(device))
                    });
                }
                handle_content(
                    send,
                    &mut recv,
                    request,
                    Content::Origin(&origin.share, origin.namespace),
                    &direct_peers.transfers,
                    device,
                )
                .await?;
                continue;
            }
            _ => Response::Error("此设备尚未获得访问权限，请使用共享码。".into()),
        };
        write_frame(&mut send, &encode(&response, RESPONSE_LIMIT)?).await?;
        send.finish()?;
    }
    Ok(())
}

// Keep the original first frame for older readers. The timestamp trailer records
// when each member reported, not when a receiver retrieved its history.
async fn send_reports(send: &mut SendStream, reports: Reports) -> Result<()> {
    let payload = encode(&Response::Copies(reports.copies), INDEX_MAX_BYTES)?;
    if payload.len() > RESPONSE_LIMIT {
        write_frame(
            send,
            &encode(&Response::CopyChunks(payload.len()), RESPONSE_LIMIT)?,
        )
        .await?;
    }
    for batch in payload.chunks(RESPONSE_LIMIT) {
        write_frame(send, batch).await?;
    }
    write_frame(send, &encode(&reports.times, RESPONSE_LIMIT)?).await?;
    send.finish()?;
    Ok(())
}

async fn read_reports(recv: &mut RecvStream) -> Result<Reports> {
    let mut response = read_frame(recv, RESPONSE_LIMIT).await?;
    if let Response::CopyChunks(size) = response {
        ensure!(
            (RESPONSE_LIMIT + 1..=INDEX_MAX_BYTES).contains(&size),
            "invalid report size"
        );
        let mut payload = Vec::new();
        while payload.len() < size {
            let batch = read_payload(recv, RESPONSE_LIMIT.min(size - payload.len())).await?;
            ensure!(!batch.is_empty(), "empty inventory batch");
            payload.extend(batch);
        }
        response = serde_json::from_slice(&payload)?;
    }
    let Response::Copies(copies) = response else {
        bail!("this peer does not support copy inventories")
    };
    // Legacy publishers end the stream immediately after Copies.
    let times = read_frame(recv, RESPONSE_LIMIT).await.unwrap_or_default();
    Ok(Reports { copies, times })
}

fn register(
    origin: &Origin,
    device: EndpointId,
    stamp: Stamp,
    announcement: Option<Announcement>,
    device_name: Option<String>,
) -> Result<Response> {
    let ticket = Ticket::issue(&origin.identity, origin.namespace, device)?;
    let routes = remember_announcement(
        &origin.state,
        origin.identity.public(),
        ticket.clone(),
        announcement,
    )?;
    Ok(Response::Registered {
        replica: Replica {
            ticket,
            stamp: Some(stamp),
            paged_upload: true,
            block_upload: origin.writable_directory().is_ok()
                && Catalog::open(&origin.state)?
                    .load_storage()?
                    .options
                    .block_store,
        },
        routes,
        device_name,
    })
}

fn remember_announcement(
    state: &Path,
    origin: EndpointId,
    ticket: Ticket,
    announcement: Option<Announcement>,
) -> Result<Vec<Route>> {
    let mut catalog = Catalog::open(state)?;
    let share = ticket.share;
    if let Some(announcement) = announcement {
        catalog.remember_routes(
            origin,
            share,
            &[Route {
                ticket,
                announcement,
            }],
        )?;
    }
    catalog.routes(share)
}

type VerifiedCopies = Arc<std::sync::Mutex<BTreeMap<String, (String, crate::catalog::ScanStamp)>>>;

async fn handle_replica(
    conn: Connection,
    state: &Path,
    identity_state: &Path,
    direct_peers: &DirectPeers,
    identity: &SecretKey,
    verified: VerifiedCopies,
    (mut send, recv, request): (SendStream, RecvStream, Request),
) -> Result<()> {
    let device = conn.remote_id();
    if let Request::Redeem { share, credential } = request {
        let reply = match invite::redeem(state, identity_state, identity, device, share, credential)
        {
            Ok(reply) => reply,
            Err(error) if error.is::<crate::InvitationExpired>() => {
                Response::Error(crate::InvitationExpired.to_string())
            }
            Err(error) if error.is::<crate::InvitationRejected>() => {
                Response::Error(crate::InvitationRejected.to_string())
            }
            Err(_) => Response::Error("暂时无法验证共享码，请稍后重试".into()),
        };
        write_frame(&mut send, &encode(&reply, RESPONSE_LIMIT)?).await?;
        send.finish()?;
        let _ = timeout(IO_TIMEOUT, send.stopped()).await;
        return Ok(());
    }
    let enrolled = (|| -> Result<(EndpointId, ShareId, Group)> {
        let ticket = match &request {
            Request::PeerHello { ticket, .. } | Request::WatchPresence { ticket, .. } => ticket,
            _ => bail!("a share membership is required"),
        };
        let catalog = Catalog::open(state)?;
        let (origin, replica) = catalog
            .replica_owner()?
            .context("no active shared replica")?;
        let share = replica.ticket.share;
        ticket.verify(origin.id, share, device)?;
        catalog.peer_connected(share, device)?;
        let group = direct_peers
            .presence
            .group(origin.id, identity.clone(), replica.ticket)?;
        Ok((origin.id, share, group))
    })();
    let (origin, share, group) = match enrolled {
        Ok(enrolled) => enrolled,
        Err(_) => {
            write_frame(
                &mut send,
                &encode(
                    &Response::Error("share membership required".into()),
                    RESPONSE_LIMIT,
                )?,
            )
            .await?;
            send.finish()?;
            return Ok(());
        }
    };
    if let Request::WatchPresence {
        fast_heartbeat,
        mesh,
        ..
    } = request
    {
        return serve_presence(
            send,
            recv,
            &group,
            direct_peers,
            &conn,
            fast_heartbeat,
            mesh,
        )
        .await;
    }
    let Request::PeerHello {
        ticket,
        announcement,
        compare_changes,
        directories,
    } = request
    else {
        bail!("expected peer introduction");
    };
    let mut routes = remember_announcement(state, origin, ticket, announcement)?;
    // Send our own fresh route as well. The compact invitation only supplies
    // bootstrap addresses, and the sender is usually absent from its own catalog.
    if origin.as_bytes() == &share
        && let Some(addresses) = direct_peers.advertised.read().unwrap().clone()
    {
        let (_, replica) = Catalog::open(state)?
            .replica_owner()?
            .context("missing membership")?;
        routes.retain(|route| route.ticket.member != identity.public());
        routes.truncate(peer::MAX_ROUTES - 1);
        routes.push(Route {
            ticket: replica.ticket,
            announcement: direct_peers.announcement(identity, origin, addresses)?,
        });
    }
    write_frame(
        &mut send,
        &encode(&Response::Members(routes), RESPONSE_LIMIT)?,
    )
    .await?;
    send.finish()?;
    let mut tracked = None;
    while let Ok(Ok((send, mut recv))) = timeout(IO_TIMEOUT, conn.accept_bi()).await {
        match read_frame(&mut recv, REQUEST_LIMIT).await? {
            request @ (Request::Changes | Request::RepositoryChanges(_)) => {
                let mut send = send;
                let mut view = Catalog::open(state)?.member_view()?;
                if !directories {
                    view.pending.retain(|_, e| !e.directory);
                }
                let changes = match request {
                    Request::RepositoryChanges(digest) if digest == view.digest() => Vec::new(),
                    Request::RepositoryChanges(digest)
                        if compare_changes
                            && origin.as_bytes() == &share
                            && digest != crate::changes::View::default().digest()
                            && !view.pending.is_empty() =>
                    {
                        // The comparison sends its own response header.
                        let edits = changeset::select(&mut send, &mut recv, view).await?;
                        changeset::send_batches(send, &edits).await?;
                        continue;
                    }
                    _ => view.pending.into_values().collect(),
                };
                write_frame(&mut send, &encode(&Response::Changes, RESPONSE_LIMIT)?).await?;
                changeset::send_batches(send, &changes).await?;
            }
            Request::LocalCopies => {
                let state = state.to_owned();
                let verified = verified.clone();
                let member = identity.public().to_string();
                let reports = tokio::task::spawn_blocking(move || -> Result<Reports> {
                    let catalog = Catalog::open(&state)?;
                    let (_, entries) = catalog.replica_index(share)?;
                    let stored = crate::blocks::cached_hashes(&state)?;
                    let live = if catalog.storage_config()?.kind == Some(crate::StorageKind::Files)
                    {
                        Some((
                            catalog.resident_files()?,
                            cap_std::fs::Dir::open_ambient_dir(
                                state.parent().context("missing working tree")?,
                                cap_std::ambient_authority(),
                            )?,
                        ))
                    } else {
                        None
                    };
                    let mut files = BTreeMap::new();
                    let mut previous = verified.lock().unwrap();
                    let mut next = BTreeMap::new();
                    for entry in entries {
                        if !catalog.is_released(&entry)?
                            && (stored.contains(&entry.hash)
                                || live.as_ref().is_some_and(|(resident, root)| {
                                    resident.get(&entry.path) == Some(&entry.hash)
                                        && crate::catalog::verified_working_copy(
                                            &state, root, &entry, &previous, &mut next,
                                        )
                                        .unwrap_or(false)
                                })
                                || crate::catalog::body_is_valid(
                                    &state.join("cache").join(&entry.hash),
                                    &entry,
                                )
                                .unwrap_or(false))
                        {
                            files.insert(entry.path, entry.hash);
                        }
                    }
                    *previous = next;
                    Ok(Reports {
                        copies: BTreeMap::from([(member, files)]),
                        times: BTreeMap::new(),
                    })
                })
                .await??;
                let mut send = send;
                send_reports(&mut send, reports).await?;
            }
            Request::VerifyCopy { path, hash } if origin.as_bytes() == &share => {
                let state = state.to_owned();
                let result = tokio::task::spawn_blocking(move || -> Result<()> {
                    let _guard = Catalog::try_lock_replication(&state)?;
                    Catalog::open(&state)?.replica_file(share, &path, &hash)?;
                    Ok(())
                })
                .await?;
                let reply = if result.is_ok() {
                    Response::Stored
                } else {
                    Response::Conflict
                };
                let mut send = send;
                write_frame(&mut send, &encode(&reply, RESPONSE_LIMIT)?).await?;
                send.finish()?;
            }
            Request::Hold { path, hash, hold } if device == origin => {
                respond_hold(send, state, share, path, hash, hold).await?;
            }
            Request::Index if origin.as_bytes() != &share => {
                if conn.alpn() != presence::mesh::ALPN {
                    tracked
                        .get_or_insert_with(|| (direct_peers.track(device), group.track(device)));
                }
                let state = state.to_owned();
                let (replica, entries) =
                    tokio::task::spawn_blocking(move || Catalog::open(&state)?.signed_base(share))
                        .await??;
                send_index(send, &entries, replica.stamp).await?;
            }
            Request::ImageIndex(batch) => {
                image_index::serve(
                    send,
                    image_index::Source::Member(state.to_owned(), share),
                    batch,
                )
                .await?;
            }
            request
            @ (Request::File { .. } | Request::Previews(_) | Request::BlockBatch { .. }) => {
                if conn.alpn() != presence::mesh::ALPN {
                    tracked
                        .get_or_insert_with(|| (direct_peers.track(device), group.track(device)));
                }
                let result = handle_content(
                    send,
                    &mut recv,
                    request,
                    Content::Replica(state, share),
                    &direct_peers.transfers,
                    device,
                )
                .await;
                #[cfg(test)]
                if result
                    .as_ref()
                    .is_err_and(|e| e.is::<parts::batch::fault_tests::Disconnect>())
                {
                    conn.close(1u32.into(), b"test disconnect");
                }
                result?
            }
            _ => bail!("unexpected content request"),
        }
    }
    Ok(())
}

async fn respond_hold(
    mut send: SendStream,
    state: &Path,
    share: ShareId,
    path: String,
    hash: String,
    hold: bool,
) -> Result<()> {
    let state = state.to_owned();
    let result = tokio::task::spawn_blocking(move || -> Result<()> {
        let _guard = Catalog::lock_replication(&state)?;
        let catalog = Catalog::open(&state)?;
        if hold {
            catalog.reserve_replica(share, &path, &hash)?;
        } else {
            catalog.set_hold(&path, &hash, false)?;
        }
        Ok(())
    })
    .await?;
    let response = match result {
        Ok(()) => Response::Stored,
        Err(error) => Response::Error(format!("{error:#}")),
    };
    write_frame(&mut send, &encode(&response, RESPONSE_LIMIT)?).await?;
    send.finish()?;
    Ok(())
}

async fn accept_reverse_requests(
    conn: &Connection,
    state: &Path,
    share: ShareId,
    peers: &DirectPeers,
) -> Result<()> {
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            _ = requests.join_next(), if !requests.is_empty() => {}
            stream = conn.accept_bi() => {
                let (send, mut recv) = stream?;
                if requests.len() >= 8 { continue; }
                let state = state.to_owned();
                let device = conn.remote_id();
                let transfers = peers.transfers.clone();
                requests.spawn(async move {
                    let result = async {
                        match read_frame(&mut recv, REQUEST_LIMIT).await? {
                            Request::Hold { path, hash, hold } => respond_hold(send, &state, share, path, hash, hold).await,
                            request @ Request::File { .. } => handle_content(send, &mut recv, request,
                                Content::Replica(&state, share), &transfers, device).await,
                            _ => bail!("unexpected reverse request"),
                        }
                    }.await;
                    if let Err(error) = result { eprintln!("Reverse request ended: {error:#}"); }
                });
            }
        }
    }
}

fn transfer_idle_timeout() -> Duration {
    #[cfg(test)]
    {
        let override_ms = TEST_TRANSFER_IDLE_MS.load(std::sync::atomic::Ordering::Relaxed);
        if override_ms > 0 {
            return Duration::from_millis(override_ms);
        }
    }
    IO_TIMEOUT
}

/// 逐块发送；每块都有空闲超时，整次传输不设总期限。
async fn copy_file(
    mut file: impl AsyncRead + Unpin,
    send: &mut SendStream,
    transfer: &Transfer,
) -> Result<u64> {
    let idle = transfer_idle_timeout();
    let mut buffer = vec![0; TRANSFER_CHUNK];
    let mut copied = 0u64;
    loop {
        let count = timeout(idle, file.read(&mut buffer))
            .await
            .context("reading shared file timed out")??;
        if count == 0 {
            break;
        }
        copied += count as u64;
        timeout(idle, send.write_all(&buffer[..count]))
            .await
            .context("sending file data timed out")??;
        transfer.progress(count, count);
    }
    Ok(copied)
}

async fn send_delta(
    file: impl AsyncRead + Unpin,
    size: u64,
    send: &mut SendStream,
    recv: &mut RecvStream,
    transfer: &Transfer,
) -> Result<()> {
    let idle = transfer_idle_timeout();
    let data = read_payload_within(recv, delta::SIGNATURE_LIMIT, idle).await?;
    let signature = delta::Signature::decode(&data)?;
    let mut chunker = signature.chunks(file);
    let chunks = chunker.as_stream();
    tokio::pin!(chunks);
    let mut processed = 0;
    while let Some(chunk) = timeout(idle, chunks.next())
        .await
        .context("reading delta timed out")?
    {
        let chunk = chunk?;
        processed += chunk.length as u64;
        if let Some(index) = signature.find(&chunk.data) {
            timeout(idle, send.write_u32(delta::COPY_FLAG | index)).await??;
            transfer.progress(chunk.length, 0);
        } else {
            write_frame(send, &chunk.data).await?;
            transfer.progress(chunk.length, chunk.length);
        }
    }
    ensure!(
        processed == size,
        "indexed file was truncated during delta transfer"
    );
    timeout(idle, send.write_u32(0)).await??;
    Ok(())
}

/// 索引拆成：响应头、若干批、空帧结束标记。
fn index_frames(entries: &[FileEntry]) -> Result<Vec<Vec<u8>>> {
    let mut frames = vec![encode(&Response::Index, RESPONSE_LIMIT)?];
    for batch in entries.chunks(INDEX_BATCH) {
        let payload = serde_json::to_vec(batch)?;
        ensure!(
            payload.len() <= RESPONSE_LIMIT,
            "index batch exceeds the {RESPONSE_LIMIT}-byte frame limit"
        );
        frames.push(payload);
    }
    frames.push(Vec::new());
    Ok(frames)
}

async fn send_index(
    mut send: SendStream,
    entries: &[FileEntry],
    stamp: Option<Stamp>,
) -> Result<()> {
    let mut frames = index_frames(entries)?;
    if let Some(stamp) = stamp {
        frames[0] = encode(&Response::PeerIndex(stamp), RESPONSE_LIMIT)?;
    }
    for frame in frames {
        write_frame(&mut send, &frame).await?;
    }
    send.finish()?;
    Ok(())
}

enum Content<'a> {
    Origin(&'a Share, ShareId),
    Replica(&'a Path, ShareId),
}

async fn handle_content(
    mut send: SendStream,
    recv: &mut RecvStream,
    request: Request,
    content: Content<'_>,
    transfers: &Transfers,
    device: EndpointId,
) -> Result<()> {
    match request {
        Request::BlockBatch { version: 1, files } => {
            parts::batch::serve(files, content, transfers, device, &mut send, recv).await?;
        }
        Request::Previews(hashes) => {
            ensure!(
                (1..=PREVIEW_BATCH).contains(&hashes.len()),
                "invalid thumbnail batch size"
            );
            let previews = match content {
                Content::Origin(share, _) => hashes
                    .iter()
                    .map(|hash| share.preview(hash))
                    .collect::<Result<Vec<_>>>(),
                Content::Replica(state, share) => {
                    let state = state.to_owned();
                    tokio::task::spawn_blocking(move || {
                        let catalog = Catalog::open(&state)?;
                        hashes
                            .iter()
                            .map(|hash| catalog.replica_preview(share, hash))
                            .collect()
                    })
                    .await?
                }
            };
            match previews {
                Ok(previews) => {
                    write_frame(&mut send, &encode(&Response::Previews, RESPONSE_LIMIT)?).await?;
                    for preview in previews {
                        write_frame(&mut send, &preview).await?;
                    }
                }
                Err(_) => {
                    let reply = Response::Error(
                        "thumbnail unavailable; sync again after restarting the publisher".into(),
                    );
                    write_frame(&mut send, &encode(&reply, RESPONSE_LIMIT)?).await?;
                }
            }
        }
        Request::File {
            path,
            hash,
            adaptive,
            blocks,
            window,
            delta,
            offset,
        } => {
            let namespace = match content {
                Content::Origin(_, id) | Content::Replica(_, id) => id,
            };
            let source = match content {
                Content::Origin(share, _) => share
                    .entry(&path, &hash)
                    .ok_or_else(|| anyhow::Error::from(StaleFile))
                    .and_then(|entry| {
                        share
                            .open(&entry)
                            .map(|file| (entry, ranges::Source::File(file)))
                    }),
                Content::Replica(state, share) => {
                    let state = state.to_owned();
                    tokio::task::spawn_blocking(move || {
                        let catalog = Catalog::open(&state)?;
                        if let Some(w) = window {
                            let entry = catalog.readable_entry(share, &path, &hash)?;
                            if let Some(source) = w.load_store(&state, &entry)? {
                                catalog.readable_entry(share, &path, &hash)?;
                                return Ok((entry, source));
                            }
                        }
                        catalog
                            .replica_file(share, &path, &hash)
                            .map(|(entry, file)| (entry, ranges::Source::File(file)))
                    })
                    .await?
                }
            };
            match source {
                Ok((entry, file)) => {
                    let transfer =
                        transfers.start(&presence::share_label(namespace), device, &entry, true);
                    if let Some(window) = window {
                        ensure!(
                            blocks && !delta && offset.is_none(),
                            "invalid range request"
                        );
                        ranges::serve(file, &entry, window, &mut send, recv, &transfer).await?;
                        send.finish()?;
                        transfer.complete_sent_part();
                        return Ok(());
                    }
                    let ranges::Source::File(file) = file else {
                        bail!("unexpected block source")
                    };
                    if blocks && parts::supported(&entry) {
                        write_frame(&mut send, &encode(&Response::BlockPlan, RESPONSE_LIMIT)?)
                            .await?;
                        parts::send_parts(file, &entry, &mut send, recv, &transfer, adaptive)
                            .await?;
                        send.finish()?;
                        transfer.complete_sent_part();
                        return Ok(());
                    }
                    let mut file = tokio::fs::File::from_std(file);
                    let start = offset.unwrap_or_default();
                    ensure!(
                        start <= entry.size && (start == 0 || !delta),
                        "invalid file range"
                    );
                    if start > 0 {
                        tokio::io::AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(start))
                            .await?;
                        transfer.progress(start as usize, 0);
                    }
                    let file = file.take(entry.size - start);
                    if delta && entry.size >= delta::MIN_FILE_SIZE {
                        write_frame(&mut send, &encode(&Response::Delta, RESPONSE_LIMIT)?).await?;
                        send_delta(file, entry.size, &mut send, recv, &transfer).await?;
                    } else {
                        let response = if start > 0 {
                            Response::Range(start)
                        } else {
                            Response::File
                        };
                        write_frame(&mut send, &encode(&response, RESPONSE_LIMIT)?).await?;
                        let copied = copy_file(file, &mut send, &transfer).await?;
                        if copied != entry.size - start {
                            // Close cleanly so the receiver can refresh the stale index.
                            let _ = send.finish();
                            bail!("indexed file was truncated during transfer");
                        }
                    }
                    send.finish()?;
                    transfer.complete();
                    return Ok(());
                }
                Err(error) => {
                    let reply = if error.is::<StaleFile>() {
                        Response::Stale
                    } else {
                        Response::Error(format!("{error:#}"))
                    };
                    write_frame(&mut send, &encode(&reply, RESPONSE_LIMIT)?).await?;
                }
            }
        }
        _ => bail!("unexpected content request"),
    }
    send.finish()?;
    Ok(())
}

/// 发请求并读回响应头；错误分支交给各调用方判断（文件请求要区分"版本过期"）。
async fn request(conn: &Connection, request: Request) -> Result<(RecvStream, Response)> {
    request_within(conn, request, IO_TIMEOUT).await
}

async fn request_within(
    conn: &Connection,
    request: Request,
    wait: Duration,
) -> Result<(RecvStream, Response)> {
    let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
    write_frame(&mut send, &encode(&request, REQUEST_LIMIT)?).await?;
    send.finish()?;
    let response = read_frame_within(&mut recv, RESPONSE_LIMIT, wait).await?;
    Ok((recv, response))
}

pub(crate) struct FetchedIndex {
    pub changes: Vec<crate::changes::Change>,
    pub entries: Vec<FileEntry>,
    pub replica: Option<Replica>,
    images: Option<(Endpoint, Connection, bool)>,
}

impl FetchedIndex {
    pub fn cached(replica: Replica, entries: Vec<FileEntry>) -> Self {
        Self {
            entries,
            replica: Some(replica),
            images: None,
            changes: Vec::new(),
        }
    }
    /// Persist the verified directory before waiting on any optional image work.
    pub async fn finish_images(&mut self, state: &Path, directory_only: bool) {
        if let Some((endpoint, conn, previews)) = self.images.take() {
            if !directory_only {
                if previews {
                    cache_previews(&conn, &self.entries, state).await;
                }
                if self.replica.is_some() {
                    image_index::sync(&conn, state, &self.entries).await;
                }
            }
            endpoint.close().await;
        }
    }
}

pub(crate) struct IndexOptions {
    pub token: Option<[u8; 32]>,
    pub force: bool,
    pub fetch_previews: bool,
}

pub(crate) async fn fetch_index(
    identity: SecretKey,
    peer: Peer,
    predefined_hosts: &[String],
    options: IndexOptions,
    state: &Path,
    direct_peers: &DirectPeers,
    listen: Option<Addresses>,
) -> Result<FetchedIndex> {
    let endpoint = endpoint(identity.clone(), None).await?;
    let result = async {
        let enrolled = Catalog::open(state)?.replica(peer)?;
        let wait = if enrolled.is_some() && peer.share.is_some() {
            Duration::from_secs(3)
        } else {
            IO_TIMEOUT + Duration::from_secs(1)
        };
        let (conn, _tracked) = timeout(
            wait,
            connect(
                &endpoint,
                peer,
                predefined_hosts,
                direct_peers,
                enrolled.as_ref().map(|r| r.ticket.share),
            ),
        )
        .await
        .context("index connection timed out")??;
        let delegated = enrolled.filter(|r| r.ticket.delegated());
        if let Some(replica) = delegated {
            ensure!(
                matches!(
                    request(&conn, Request::Present(replica.ticket)).await?.1,
                    Response::Joined
                ),
                "membership rejected"
            );
        } else if let Some(token) = options.token {
            match request(&conn, Request::Join { token }).await?.1 {
                Response::Joined => {}
                Response::Error(message) => bail!("{message}"),
                _ => bail!("publisher does not support share codes"),
            }
        }
        let index = if options.force && peer.share.is_some() {
            Request::ForceIndex
        } else {
            Request::Index
        };
        let (recv, response) = request_within(&conn, index, INDEX_TIMEOUT)
            .await
            .context("读取发布端索引响应失败")?;
        match response {
            Response::Index => {}
            Response::Error(message) => bail!("publisher: {message}"),
            _ => bail!("expected a directory index"),
        }
        let entries = read_index(recv).await?;
        let desktop = state.file_name().is_some_and(|name| name == ".RustSync");
        if options.fetch_previews && !desktop {
            cache_previews(&conn, &entries, state).await;
        }
        let announcement = listen
            .map(|addr| direct_peers.announcement(&identity, peer.id, addr))
            .transpose()?;
        let replica = match request(&conn, Request::Register { announcement }).await {
            Ok((
                _,
                Response::Registered {
                    replica,
                    routes,
                    device_name,
                },
            )) => {
                let share = replica.ticket.share;
                replica.ticket.verify(peer.id, share, identity.public())?;
                replica.legacy_stamp()?.verify(peer.id, share, &entries)?;
                let mut catalog = Catalog::open(state)?;
                catalog.remember_routes(peer.id, share, &routes)?;
                if let Some(name) = device_name.filter(|name| {
                    name.chars().count() <= 80 && !name.chars().any(char::is_control)
                }) {
                    catalog.set_publisher_name(peer, &name)?;
                }
                Some(replica)
            }
            Ok((_, Response::Error(message))) => bail!("publisher: {message}"),
            // A rustsync/2 publisher predating peer support closes the registration stream.
            _ => None,
        };
        let images = desktop.then(|| (endpoint.clone(), conn, options.fetch_previews));
        Ok(FetchedIndex {
            changes: Vec::new(),
            entries,
            replica,
            images,
        })
    }
    .await;
    if result.as_ref().map_or(true, |index| index.images.is_none()) {
        endpoint.close().await;
    }
    result
}

async fn read_index(mut recv: RecvStream) -> Result<Vec<FileEntry>> {
    let mut entries = Vec::new();
    let mut received = 0usize;
    loop {
        let payload = read_payload(&mut recv, RESPONSE_LIMIT).await?;
        if payload.is_empty() {
            break;
        }
        received = received.saturating_add(payload.len());
        ensure!(
            received <= INDEX_MAX_BYTES,
            "publisher index exceeds the {INDEX_MAX_BYTES}-byte limit"
        );
        let batch: Vec<FileEntry> = serde_json::from_slice(&payload)?;
        for entry in &batch {
            entry.validate()?;
        }
        ensure!(
            entries.len() + batch.len() <= INDEX_MAX_ENTRIES,
            "publisher index exceeds the {INDEX_MAX_ENTRIES}-file limit"
        );
        entries.extend(batch);
    }
    ensure!(
        entries.windows(2).all(|pair| pair[0].path < pair[1].path),
        "unsorted or duplicate index paths"
    );
    Ok(entries)
}

async fn cache_previews(conn: &Connection, entries: &[FileEntry], state: &Path) {
    let previews: BTreeSet<_> = entries
        .iter()
        .filter_map(|entry| entry.preview_hash.as_ref())
        .collect();
    let missing: Vec<_> = previews
        .into_iter()
        .filter(|hash| thumbnail::read(state, hash).is_err())
        .cloned()
        .collect();
    for hash in &missing {
        if let Ok(path) = thumbnail::path(state, hash) {
            let _ = fs::remove_file(path);
        }
    }
    let progress = crate::index_task::Task::new(state, "同步缩略图", missing.len());
    for batch in missing.chunks(PREVIEW_BATCH) {
        // 缩略图是可再生的附属数据，缺失或损坏不应该连累索引落库。
        match fetch_previews(conn, batch, state).await {
            Ok(false) if batch.len() > 1 => {
                // v2 发布端在任意一张缩略图不可用时会拒绝整批。
                for hash in batch {
                    if let Err(error) =
                        fetch_previews(conn, std::slice::from_ref(hash), state).await
                    {
                        eprintln!("Thumbnail fallback interrupted: {error:#}");
                        break;
                    }
                }
            }
            Err(error) => eprintln!("Skipped {} thumbnail(s): {error:#}", batch.len()),
            Ok(_) => {}
        }
        progress.advance(batch.len());
    }
}

pub(crate) struct ReplicaClient<'a> {
    pub identity: SecretKey,
    pub origin: Peer,
    pub replica: Replica,
    pub listen: Option<Addresses>,
    pub state: &'a Path,
    pub direct_peers: &'a DirectPeers,
    pub fetch_previews: bool,
}

impl ReplicaClient<'_> {
    pub fn candidates(&self) -> Result<Vec<Peer>> {
        let active = self.group()?.connected();
        let mut peers: Vec<_> = self
            .presence_targets(Vec::new())?
            .into_iter()
            .filter(|(peer, _)| peer.id != self.origin.id)
            .map(|(peer, _)| peer)
            .collect();
        peers.sort_by_key(|p| !active.contains(&p.id));
        Ok(peers)
    }

    fn alternatives(&self, peer: Peer) -> Result<Vec<String>> {
        Ok(Catalog::open(self.state)?
            .routes(self.replica.ticket.share)?
            .into_iter()
            .find(|route| {
                route.ticket.member == peer.id
                    && route
                        .verify(self.origin.id, self.replica.ticket.share)
                        .is_ok()
            })
            .map_or_else(Vec::new, |route| route.announcement.addresses.alternatives))
    }

    pub fn presence_targets(&self, hosts: Vec<String>) -> Result<Vec<(Peer, Vec<String>)>> {
        // Read and verify the directory once per discovery round. Addresses
        // observed by neighbors are ephemeral and never overwrite signed ones.
        let mut targets = Vec::new();
        if !self.origin.is_repository() {
            targets.push((self.origin, hosts.clone()));
        }
        let mut observed = self.group()?.candidates();
        let local = self.identity.public();
        for route in Catalog::open(self.state)?.routes(self.replica.ticket.share)? {
            let id = route.ticket.member;
            if id == local
                || id == self.origin.id
                || route
                    .verify(self.origin.id, self.replica.ticket.share)
                    .is_err()
            {
                continue;
            }
            let addresses = route.announcement.addresses;
            targets.push((
                Peer {
                    id,
                    addr: addresses.address,
                    share: None,
                },
                addresses.alternatives,
            ));
        }
        for (peer, hosts) in &mut targets {
            if let Some(addresses) = observed.remove(&peer.id) {
                hosts.extend(
                    addresses
                        .into_iter()
                        .filter(|addr| *addr != peer.addr)
                        .map(|addr| addr.to_string()),
                );
            }
        }
        if self.origin.is_repository() {
            for (_, alternatives) in &mut targets {
                alternatives.extend_from_slice(&hosts);
            }
        }
        for (id, addresses) in observed {
            let mut addresses = addresses.into_iter();
            if let Some(addr) = addresses.next() {
                targets.push((
                    Peer {
                        id,
                        addr,
                        share: None,
                    },
                    addresses.map(|addr| addr.to_string()).collect(),
                ));
            }
        }
        Ok(targets)
    }

    pub fn group(&self) -> Result<Group> {
        self.direct_peers.presence.group(
            self.origin.id,
            self.identity.clone(),
            self.replica.ticket.clone(),
        )
    }

    async fn connect(
        &self,
        endpoint: &Endpoint,
        peer: Peer,
        hosts: &[String],
    ) -> Result<Connection> {
        let alternatives = if peer.id == self.origin.id || !hosts.is_empty() {
            hosts.to_vec()
        } else {
            self.alternatives(peer)?
        };
        let conn = timeout(
            self.direct_peers
                .polls
                .timeout(self.replica.ticket.share, peer.id),
            routed_dial(
                endpoint,
                peer,
                &alternatives,
                self.direct_peers,
                Some(self.replica.ticket.share),
            ),
        )
        .await
        .context("peer connection timed out")??;
        let announcement = self
            .listen
            .clone()
            .map(|addr| {
                self.direct_peers
                    .announcement(&self.identity, self.origin.id, addr)
            })
            .transpose()?;
        let (_, response) = request(
            &conn,
            Request::PeerHello {
                ticket: self.replica.ticket.clone(),
                announcement,
                compare_changes: self.origin.is_repository(),
                directories: self.origin.is_repository(),
            },
        )
        .await?;
        let Response::Members(routes) = response else {
            bail!("peer rejected share membership")
        };
        let mut catalog = Catalog::open(self.state)?;
        catalog.peer_connected(self.replica.ticket.share, peer.id)?;
        catalog.remember_routes(self.origin.id, self.replica.ticket.share, &routes)?;
        Ok(conn)
    }

    pub async fn inventory(&self, hosts: &[String], files: &[FileEntry]) -> Result<Reports> {
        let endpoint = endpoint(self.identity.clone(), None).await?;
        let offline =
            self.origin.is_repository() || Catalog::open(self.state)?.member_view()?.offline;
        let result = async {
            ensure!(!offline, "use member inventories");
            let conn = routed_dial(
                &endpoint,
                self.origin,
                hosts,
                self.direct_peers,
                Some(self.replica.ticket.share),
            )
            .await?;
            let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
            write_frame(&mut send, &encode(&Request::Inventory, REQUEST_LIMIT)?).await?;
            for frame in index_frames(files)?.into_iter().skip(1) {
                write_frame(&mut send, &frame).await?;
            }
            send.finish()?;
            read_reports(&mut recv).await
        }
        .await;
        let result = match result {
            Ok(reports) => Ok(reports),
            Err(err) => {
                // Collect only each authenticated peer's own inventory. A member
                // cannot overwrite another device's record, including the origin's.
                let mut reports = Reports::default();
                let active = self.group()?.connected();
                for peer in self
                    .candidates()?
                    .into_iter()
                    .filter(|p| active.contains(&p.id))
                {
                    let Ok(conn) = self.connect(&endpoint, peer, &[]).await else {
                        continue;
                    };
                    let Ok((mut send, mut recv)) = conn.open_bi().await else {
                        continue;
                    };
                    if write_frame(&mut send, &encode(&Request::LocalCopies, REQUEST_LIMIT)?)
                        .await
                        .is_err()
                        || send.finish().is_err()
                    {
                        continue;
                    }
                    let id = peer.id.to_string();
                    if let Ok(mut own) = read_reports(&mut recv).await
                        && let Some(files) = own.copies.remove(&id)
                    {
                        reports.copies.insert(id.clone(), files);
                        reports.times.insert(id, crate::storage::now());
                    }
                }
                if reports.copies.is_empty() && !self.origin.is_repository() {
                    Err(err)
                } else {
                    Ok(reports)
                }
            }
        };
        endpoint.close().await;
        result
    }

    pub async fn verify_other_copy(&self, file: &FileEntry) -> Result<()> {
        let peers = self.candidates()?;
        let ep = endpoint(self.identity.clone(), None).await?;
        let mut verified = false;
        for peer in peers {
            let check = Request::VerifyCopy {
                path: file.path.clone(),
                hash: file.hash.clone(),
            };
            if let Ok(conn) = self.connect(&ep, peer, &[]).await
                && let Ok((_, Response::Stored)) = request_within(&conn, check, INDEX_TIMEOUT).await
            {
                verified = true;
                break;
            }
        }
        ep.close().await;
        ensure!(verified, "其他在线设备没有可验证的完整副本，已保留本机文件");
        Ok(())
    }

    pub fn hold_candidates(
        &self,
        preferred: impl IntoIterator<Item = EndpointId>,
    ) -> Result<Vec<EndpointId>> {
        let share = self.replica.ticket.share;
        let mut result: Vec<_> = preferred.into_iter().collect();
        if self
            .direct_peers
            .persistent_tracking
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            let mut connected = self.group()?.connected();
            result.retain(|id| connected.remove(id));
            result.extend(connected);
            return Ok(result);
        }
        let reverse = self.direct_peers.reverse.lock().unwrap();
        let members = reverse
            .keys()
            .filter(|(namespace, _)| *namespace == share)
            .map(|(_, id)| *id);
        for id in members.chain(self.candidates()?.into_iter().map(|peer| peer.id)) {
            if !result.contains(&id) {
                result.push(id);
            }
        }
        Ok(result)
    }

    pub async fn hold(&self, member: EndpointId, file: &FileEntry, hold: bool) -> Result<bool> {
        let request_hold = || Request::Hold {
            path: file.path.clone(),
            hash: file.hash.clone(),
            hold,
        };
        if let Some(conn) = self
            .direct_peers
            .reverse_connection(self.replica.ticket.share, member)
            && let Ok((_, response)) = request_within(&conn, request_hold(), INDEX_TIMEOUT).await
        {
            return Ok(matches!(response, Response::Stored));
        }
        if hold
            && self
                .direct_peers
                .persistent_tracking
                .load(std::sync::atomic::Ordering::Relaxed)
            && !self.group()?.connected().contains(&member)
        {
            return Ok(false);
        }
        let Some(peer) = self
            .candidates()?
            .into_iter()
            .find(|peer| peer.id == member)
        else {
            return Ok(false);
        };
        let endpoint = endpoint(self.identity.clone(), None).await?;
        let result = async {
            let conn = self.connect(&endpoint, peer, &[]).await?;
            Ok(matches!(
                request_within(&conn, request_hold(), INDEX_TIMEOUT)
                    .await?
                    .1,
                Response::Stored
            ))
        }
        .await;
        endpoint.close().await;
        result
    }

    pub async fn restore_from_members(
        &self,
        holder: EndpointId,
        entry: &FileEntry,
    ) -> Result<(NamedTempFile, u64)> {
        let mut candidates = self.hold_candidates([holder])?;
        if !candidates.contains(&holder) {
            candidates.push(holder);
        }
        // Presence may lag behind the route table during reconnection.
        for peer in self.candidates()? {
            if !candidates.contains(&peer.id) {
                candidates.push(peer.id);
            }
        }
        let mut last = None;
        for member in candidates {
            match self.restore_held(member, entry).await {
                Ok(body) => return Ok(body),
                Err(error) => last = Some(error),
            }
        }
        Err(last.context("没有已知副本")?).context("暂时无法从已知设备恢复此版本")
    }

    async fn restore_held(
        &self,
        member: EndpointId,
        entry: &FileEntry,
    ) -> Result<(NamedTempFile, u64)> {
        if let Some(conn) = self
            .direct_peers
            .reverse_connection(self.replica.ticket.share, member)
        {
            let cache = self.state.join("cache");
            fs::create_dir_all(&cache)?;
            let mut downloaded = 0;
            if let Ok(Some(file)) = transfer_file(
                &conn,
                &self.origin.folder_id(),
                entry,
                &cache,
                None,
                &mut downloaded,
                &self.direct_peers.transfers,
            )
            .await
            {
                return Ok((file, downloaded));
            }
        }
        let peer = self
            .candidates()?
            .into_iter()
            .find(|peer| peer.id == member)
            .context("持有离线副本的设备暂不可达。")?;
        self.file(peer, entry, None).await
    }

    pub async fn upload(
        &self,
        hosts: &[String],
        entry: &FileEntry,
        expected: Option<&str>,
        file: fs::File,
    ) -> Result<bool> {
        let endpoint = endpoint(self.identity.clone(), None).await?;
        let result = async {
            let conn = routed_dial(
                &endpoint,
                self.origin,
                hosts,
                self.direct_peers,
                Some(self.replica.ticket.share),
            )
            .await?;
            let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
            let transfer = self.direct_peers.transfers.start(
                &self.origin.folder_id(),
                self.origin.id,
                entry,
                true,
            );
            let blocks = self.replica.block_upload
                && parts::supported(entry)
                && (self.replica.paged_upload || entry.size <= parts::SINGLE_FRAME_MAX);
            let upload = Request::Upload {
                blocks,
                entry: entry.clone(),
                expected: expected.map(str::to_owned),
            };
            write_frame(&mut send, &encode(&upload, REQUEST_LIMIT)?).await?;
            if blocks {
                parts::send_parts(file, entry, &mut send, &mut recv, &transfer, true).await?;
            } else {
                let copied = copy_file(
                    tokio::fs::File::from_std(file).take(entry.size),
                    &mut send,
                    &transfer,
                )
                .await?;
                ensure!(copied == entry.size, "file changed while uploading");
            }
            send.finish()?;
            match read_frame_within::<Response>(&mut recv, REQUEST_LIMIT, INDEX_TIMEOUT).await? {
                Response::Stored => {
                    transfer.complete();
                    Ok(true)
                }
                Response::Conflict => Ok(false),
                Response::Error(message) => bail!("{message}"),
                _ => bail!("this peer does not accept writes"),
            }
        }
        .await;
        endpoint.close().await;
        result
    }

    pub async fn delete(&self, hosts: &[String], path: &str, digest: String) -> Result<()> {
        self.change_directory(
            hosts,
            Request::Delete {
                path: path.into(),
                digest,
            },
        )
        .await
    }

    pub async fn rename(&self, hosts: &[String], path: &str, destination: &str) -> Result<()> {
        self.change_directory(
            hosts,
            Request::Rename {
                path: path.into(),
                destination: destination.into(),
            },
        )
        .await
    }

    async fn change_directory(&self, hosts: &[String], change: Request) -> Result<()> {
        let endpoint = endpoint(self.identity.clone(), None).await?;
        let result = async {
            let conn = routed_dial(
                &endpoint,
                self.origin,
                hosts,
                self.direct_peers,
                Some(self.replica.ticket.share),
            )
            .await?;
            match request(&conn, change).await?.1 {
                Response::Stored => Ok(()),
                Response::Error(message) => bail!("{message}"),
                _ => bail!("发布端不支持此操作"),
            }
        }
        .await;
        endpoint.close().await;
        result
    }

    pub async fn invite(
        &self,
        hosts: &[String],
        kind: ShareCodeKind,
    ) -> Result<([u8; 32], SyncMode)> {
        let endpoint = endpoint(self.identity.clone(), None).await?;
        let result = async {
            let conn = routed_dial(
                &endpoint,
                self.origin,
                hosts,
                self.direct_peers,
                Some(self.replica.ticket.share),
            )
            .await?;
            match request(
                &conn,
                Request::Invite {
                    ticket: self.replica.ticket.clone(),
                    kind,
                },
            )
            .await?
            .1
            {
                Response::Invitation { token, mode } => Ok((token, mode)),
                Response::Error(message) => bail!("{message}"),
                _ => bail!("the publisher does not support member invitations"),
            }
        }
        .await;
        endpoint.close().await;
        result
    }

    pub async fn announce(&self, hosts: &[String], offset: usize) -> Result<()> {
        let listener = self.direct_peers.listener.read().unwrap().clone();
        let persistent = listener.is_some();
        let endpoint = match listener {
            Some(ep) => ep,
            None => endpoint(self.identity.clone(), None).await?,
        };
        let result = async {
            if !self.origin.is_repository() {
                let _ = self.connect(&endpoint, self.origin, hosts).await;
            }
            let mut peers = self.candidates()?;
            if !peers.is_empty() {
                let start = offset % peers.len();
                peers.rotate_left(start);
            }
            for peer in peers.into_iter().take(4) {
                let _ = self.connect(&endpoint, peer, &[]).await;
            }
            Ok(())
        }
        .await;
        if !persistent {
            endpoint.close().await;
        }
        result
    }

    async fn read_changes(
        &self,
        conn: &Connection,
        view: Option<&crate::changes::View>,
    ) -> Result<Vec<crate::changes::Change>> {
        let mut changes = Vec::new();
        if self.origin.share.is_some() {
            let mut stream = if let Some(view) = view {
                changeset::request_changes(conn, view).await?
            } else if let Ok((stream, Response::Changes)) = request(conn, Request::Changes).await {
                stream
            } else {
                return Ok(changes);
            };
            let mut total = 0;
            loop {
                let frame = read_payload(&mut stream, RESPONSE_LIMIT).await?;
                if frame.is_empty() {
                    break;
                }
                total += frame.len();
                ensure!(total <= INDEX_MAX_BYTES, "too many member changes");
                let batch: Vec<crate::changes::Change> = serde_json::from_slice(&frame)?;
                ensure!(batch.len() <= 128, "invalid member batch");
                for change in batch {
                    change.verify(self.origin.id, self.replica.ticket.share)?;
                    changes.push(change);
                }
            }
        }
        Ok(changes)
    }

    // Bridge partitions even when our own connection to the original device works.
    // Poll a rotating pair of live neighbors instead of downloading every directory.
    pub async fn neighbor_changes(&self) -> Result<Vec<crate::changes::Change>> {
        let active = self.group()?.connected();
        let mut peers: Vec<_> = self
            .candidates()?
            .into_iter()
            .filter(|p| active.contains(&p.id))
            .collect();
        if peers.is_empty() {
            return Ok(Vec::new());
        }
        let start = (crate::storage::now() / 3000) as usize % peers.len();
        peers.rotate_left(start);
        let ep = endpoint(self.identity.clone(), None).await?;
        let mut changes = Vec::new();
        for peer in peers.into_iter().take(2) {
            if let Ok(conn) = self.connect(&ep, peer, &[]).await
                && let Ok(more) = self.read_changes(&conn, None).await
            {
                changes.extend(more);
            }
        }
        ep.close().await;
        Ok(changes)
    }

    pub async fn index(&self, peer: Peer) -> Result<FetchedIndex> {
        let endpoint = endpoint(self.identity.clone(), None).await?;
        let result = async {
            let conn = self.connect(&endpoint, peer, &[]).await?;
            let group = self.group()?;
            let _tracked = (conn.alpn() != presence::mesh::ALPN)
                .then(|| (self.direct_peers.track(peer.id), group.track(peer.id)));
            let (recv, response) = request_within(&conn, Request::Index, INDEX_TIMEOUT).await?;
            let Response::PeerIndex(stamp) = response else {
                bail!("peer did not provide a signed index")
            };
            let entries = read_index(recv).await?;
            stamp.verify(self.origin.id, self.replica.ticket.share, &entries)?;
            let changes = self.read_changes(&conn, None).await?;
            if stamp.revision < self.replica.revision() {
                let (r, base) =
                    Catalog::open(self.state)?.signed_base(self.replica.ticket.share)?;
                r.legacy_stamp()?
                    .verify(self.origin.id, self.replica.ticket.share, &base)?;
                let mut index = FetchedIndex::cached(r, base);
                index.changes = changes;
                return Ok(index);
            }
            Ok(FetchedIndex {
                changes,
                images: Some((endpoint.clone(), conn, self.fetch_previews)),
                entries,
                replica: Some(Replica {
                    block_upload: self.replica.block_upload,
                    paged_upload: self.replica.paged_upload,
                    ticket: self.replica.ticket.clone(),
                    stamp: Some(stamp),
                }),
            })
        }
        .await;
        if result.is_err() {
            endpoint.close().await;
        }
        result
    }

    pub async fn file(
        &self,
        peer: Peer,
        entry: &FileEntry,
        basis: Option<PathBuf>,
    ) -> Result<(NamedTempFile, u64)> {
        let endpoint = endpoint(self.identity.clone(), None).await?;
        let cache = self.state.join("cache");
        fs::create_dir_all(&cache)?;
        let basis = prepare_basis(entry, basis).await?;
        let mut downloaded = 0;
        let result = async {
            let conn = self.connect(&endpoint, peer, &[]).await?;
            let group = self.group()?;
            let _tracked = (conn.alpn() != presence::mesh::ALPN)
                .then(|| (self.direct_peers.track(peer.id), group.track(peer.id)));
            if let Some(file) = transfer_file(
                &conn,
                &self.origin.folder_id(),
                entry,
                &cache,
                basis,
                &mut downloaded,
                &self.direct_peers.transfers,
            )
            .await?
            {
                return Ok(file);
            }
            conn.close(0u32.into(), b"retrying whole file");
            let conn = self.connect(&endpoint, peer, &[]).await?;
            transfer_file(
                &conn,
                &self.origin.folder_id(),
                entry,
                &cache,
                None,
                &mut downloaded,
                &self.direct_peers.transfers,
            )
            .await?
            .context("expected whole file")
        }
        .await;
        endpoint.close().await;
        Ok((result?, downloaded))
    }
}

async fn fetch_previews(conn: &Connection, batch: &[String], state: &Path) -> Result<bool> {
    let (mut recv, response) = request(conn, Request::Previews(batch.to_vec())).await?;
    match response {
        Response::Previews => {}
        Response::Error(_) if batch.len() > 1 => return Ok(false),
        Response::Error(message) => {
            eprintln!("Thumbnail unavailable: {message}");
            return Ok(false);
        }
        _ => bail!("expected a batch of thumbnails"),
    }
    for hash in batch {
        let data = read_payload(&mut recv, thumbnail::MAX_BYTES).await?;
        if let Err(error) = thumbnail::store(state, hash, &data) {
            eprintln!("Could not cache thumbnail {hash}: {error:#}");
        }
    }
    Ok(true)
}

pub(crate) async fn fetch_file(
    identity: SecretKey,
    peer: Peer,
    predefined_hosts: &[String],
    entry: &FileEntry,
    state: &Path,
    direct_peers: &DirectPeers,
    basis_path: Option<std::path::PathBuf>,
) -> Result<(NamedTempFile, u64)> {
    let cache = state.join("cache");
    fs::create_dir_all(&cache)?;
    let basis = prepare_basis(entry, basis_path).await?;
    let catalog = Catalog::open(state)?;
    let scope = catalog.replica(peer)?.map(|r| r.ticket.share);
    // A stale offline flag must not suppress a real reconnection. Only
    // bound the initial direct dial when no other routes are configured.
    let offline_direct = scope.is_none()
        && peer.share.is_none()
        && predefined_hosts.is_empty()
        && catalog.member_view()?.offline;
    drop(catalog);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let setup = endpoint(identity, None);
    let endpoint = if offline_direct {
        tokio::time::timeout_at(deadline, setup)
            .await
            .context("本地无可用正文，离线连接初始化超时")??
    } else {
        setup.await?
    };
    let mut downloaded = 0;
    let result = async {
        let dial = connect(&endpoint, peer, predefined_hosts, direct_peers, scope);
        let (conn, _tracked) = if offline_direct {
            tokio::time::timeout_at(deadline, dial)
                .await
                .context("本地无可用正文，离线发布端连接超时")??
        } else {
            dial.await?
        };
        match transfer_file(
            &conn,
            &peer.folder_id(),
            entry,
            &cache,
            basis,
            &mut downloaded,
            &direct_peers.transfers,
        )
        .await?
        {
            Some(file) => Ok(file),
            None => {
                conn.close(0u32.into(), b"retrying whole file");
                let (conn, _tracked) = connect(
                    &endpoint,
                    peer,
                    predefined_hosts,
                    direct_peers,
                    Catalog::open(state)?.replica(peer)?.map(|r| r.ticket.share),
                )
                .await?;
                transfer_file(
                    &conn,
                    &peer.folder_id(),
                    entry,
                    &cache,
                    None,
                    &mut downloaded,
                    &direct_peers.transfers,
                )
                .await?
                .context("expected whole file")
            }
        }
    }
    .await;
    if offline_direct && result.is_err() {
        // An unanswered QUIC handshake can also stall graceful shutdown.
        // This endpoint belongs to this single request, not the peer listener.
        let _ = timeout(Duration::from_secs(1), endpoint.close()).await;
    } else {
        endpoint.close().await;
    }
    Ok((result?, downloaded))
}

async fn prepare_basis(entry: &FileEntry, path: Option<PathBuf>) -> Result<Option<delta::Basis>> {
    Ok(match path.filter(|_| entry.size >= delta::MIN_FILE_SIZE) {
        Some(path) => tokio::task::spawn_blocking(move || delta::Basis::open(&path))
            .await?
            .unwrap_or(None),
        None => None,
    })
}

/// An old publisher ignores the optional delta flag and sends a normal file response.
/// Only send the signature after a publisher has opted in.
async fn transfer_file(
    conn: &Connection,
    folder_id: &str,
    entry: &FileEntry,
    cache: &Path,
    mut basis: Option<delta::Basis>,
    downloaded: &mut u64,
    transfers: &Transfers,
) -> Result<Option<NamedTempFile>> {
    let key = cache.join(&entry.hash);
    let offset = match transfers.offset(&key) {
        n if n < entry.size => n,
        _ => {
            let _ = std::fs::remove_file(key.with_extension("partial"));
            0
        }
    };
    if offset > 0 {
        basis = None;
    }
    let request_file = Request::File {
        adaptive: false,
        window: None,
        blocks: false,
        offset: (offset > 0).then_some(offset),
        path: entry.path.clone(),
        hash: entry.hash.clone(),
        delta: basis.is_some(),
    };
    let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
    write_frame(&mut send, &encode(&request_file, REQUEST_LIMIT)?).await?;
    if basis.is_none() {
        send.finish()?;
    }
    match read_frame(&mut recv, RESPONSE_LIMIT).await? {
        response @ (Response::File | Response::Range(_)) => {
            let partial = match response {
                Response::Range(start) => {
                    ensure!(
                        start > 0 && start == offset && start < entry.size,
                        "unexpected file range"
                    );
                    let temp = transfers
                        .take_partial(&key)
                        .context("could not restore interrupted download")?;
                    ensure!(
                        temp.as_file().metadata()?.len() == start,
                        "partial file changed"
                    );
                    Some(temp)
                }
                _ => {
                    let _ = std::fs::remove_file(key.with_extension("partial"));
                    None
                }
            };
            let transfer = transfers.start(folder_id, conn.remote_id(), entry, false);
            let resumed = partial.is_some();
            let file = receive_file(
                &mut recv,
                entry,
                cache,
                downloaded,
                &transfer,
                ReceiveMode::Download(partial),
            )
            .await;
            if resumed && file.as_ref().is_err_and(|e| e.is::<StaleFile>()) {
                return Ok(None);
            }
            let file = file?;
            transfer.complete();
            Ok(Some(file))
        }
        Response::Delta => {
            let basis = basis
                .as_mut()
                .context("publisher sent an unsolicited delta")?;
            let transfer = transfers.start(folder_id, conn.remote_id(), entry, false);
            let result = async {
                write_frame(&mut send, basis.signature()).await?;
                send.finish()?;
                receive_file(
                    &mut recv,
                    entry,
                    cache,
                    downloaded,
                    &transfer,
                    ReceiveMode::Delta(basis),
                )
                .await
            }
            .await;
            match result {
                Ok(file) => {
                    transfer.complete();
                    Ok(Some(file))
                }
                Err(error) => {
                    eprintln!(
                        "Delta for {:?} failed; fetching the whole file: {error:#}",
                        entry.path
                    );
                    Ok(None)
                }
            }
        }
        Response::Stale => Err(StaleFile.into()),
        Response::Error(message) => bail!("publisher: {message}"),
        _ => bail!("expected file contents"),
    }
}

enum ReceiveMode<'a> {
    Upload,
    Download(Option<NamedTempFile>),
    Delta(&'a mut delta::Basis),
}
async fn receive_file(
    recv: &mut RecvStream,
    entry: &FileEntry,
    cache: &Path,
    downloaded: &mut u64,
    transfer: &Transfer,
    mode: ReceiveMode<'_>,
) -> Result<NamedTempFile> {
    let resumable = matches!(mode, ReceiveMode::Download(_));
    let (temporary, mut basis) = match mode {
        ReceiveMode::Download(Some(file)) => (file, None),
        ReceiveMode::Download(None) => (
            crate::transfer::download_file(&cache.join(&entry.hash))?,
            None,
        ),
        ReceiveMode::Delta(basis) => (NamedTempFile::new_in(cache)?, Some(basis)),
        _ => (NamedTempFile::new_in(cache)?, None),
    };
    let mut output = tokio::fs::File::from_std(temporary.reopen()?);
    let mut hasher = blake3::Hasher::new();
    let mut reconstructed = 0u64;
    // Re-read the saved prefix from disk. Never trust a checkpoint as verified data.
    if output.metadata().await?.len() > 0 {
        let mut prefix = vec![0; TRANSFER_CHUNK];
        loop {
            let len = output.read(&mut prefix).await?;
            if len == 0 {
                break;
            }
            hasher.update(&prefix[..len]);
            reconstructed += len as u64;
        }
        transfer.progress(reconstructed as usize, 0);
    }
    let mut buffer = vec![
        0;
        basis
            .as_ref()
            .map_or(TRANSFER_CHUNK, |basis| basis.max_chunk)
    ];
    loop {
        let before = *downloaded;
        let count = if let Some(basis) = &mut basis {
            read_delta_block(recv, basis, &mut buffer, downloaded).await?
        } else {
            let count = match timeout(IO_TIMEOUT, recv.read(&mut buffer)).await {
                Ok(Ok(count)) => count,
                result => {
                    if resumable && reconstructed > 0 && reconstructed < entry.size {
                        output.flush().await?;
                        drop(output);
                        transfer.checkpoint(cache.join(&entry.hash), temporary);
                    }
                    bail!("file transfer interrupted: {result:?}")
                }
            };
            *downloaded = downloaded.saturating_add(count.unwrap_or(0) as u64);
            count
        };
        let Some(count) = count else { break };
        reconstructed += count as u64;
        transfer.progress(count, (*downloaded - before) as usize);
        if reconstructed > entry.size {
            return Err(StaleFile.into());
        }
        let bytes = &buffer[..count];
        hasher.update(bytes);
        output.write_all(bytes).await?;
    }
    if reconstructed != entry.size || hasher.finalize().to_hex().as_str() != entry.hash {
        return Err(StaleFile.into());
    }
    output.flush().await?;
    output.sync_all().await?;
    drop(output);
    Ok(temporary)
}

async fn read_delta_block(
    recv: &mut RecvStream,
    basis: &mut delta::Basis,
    buffer: &mut [u8],
    downloaded: &mut u64,
) -> Result<Option<usize>> {
    timeout(IO_TIMEOUT, async {
        let code = recv.read_u32().await?;
        if code == 0 {
            return Ok(None);
        }
        if code & delta::COPY_FLAG != 0 {
            let len = basis.copy_block(code & !delta::COPY_FLAG, buffer).await?;
            return Ok(Some(len));
        }
        let len = code as usize;
        ensure!(len <= buffer.len(), "delta literal exceeds the chunk size");
        recv.read_exact(&mut buffer[..len]).await?;
        *downloaded = downloaded.saturating_add(len as u64);
        Ok(Some(len))
    })
    .await
    .context("receiving delta block timed out")?
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Instant};

    use tempfile::tempdir;

    use super::*;

    fn sample_entry(index: usize, padding: usize) -> FileEntry {
        FileEntry {
            path: format!("{index:07}-{}", "p".repeat(padding)),
            size: 1,
            hash: "a".repeat(64),
            preview_hash: None,
            times: None,
            scan: None,
        }
    }

    #[tokio::test]
    async fn retired_cache_reuses_only_verified_resident_and_reconnects() -> Result<()> {
        let tmp = tempdir()?;
        let dir = tmp.path().join("files");
        fs::create_dir(&dir)?;
        let receiver = crate::Receiver::open_device(&tmp.path().join("device"))?.in_folder(&dir)?;
        let server = endpoint(SecretKey::generate(), Some("127.0.0.1:0".parse()?)).await?;
        let peer = Peer {
            id: server.id(),
            addr: server.bound_sockets()[0],
            share: None,
        };
        let body = b"resident";
        let mut entry = sample_entry(1, 2);
        entry.size = body.len() as u64;
        entry.hash = blake3::hash(body).to_string();
        let path = dir.join(&entry.path);
        fs::write(&path, body)?;
        let mut cat = Catalog::open(&receiver.state)?;
        cat.update_storage(|s| s.kind = Some(crate::StorageKind::Files))?;
        cat.save_index(peer, std::slice::from_ref(&entry), None, None, vec![], true)?;
        assert!(cat.stage_download_body(&entry)?.is_none());
        cat.mark_materialized(&entry)?;
        let (cache, n) = receiver.get_with_stats(&entry.path).await?;
        assert_eq!(n, 0);
        assert_eq!(fs::read(&cache)?, body);
        fs::remove_file(cache)?;
        fs::write(&path, b"modified")?;
        let publisher = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            assert!(matches!(
                read_frame(&mut recv, REQUEST_LIMIT).await.unwrap(),
                Request::File { .. }
            ));
            write_frame(&mut send, &encode(&Response::File, RESPONSE_LIMIT).unwrap())
                .await
                .unwrap();
            send.write_all(body).await.unwrap();
            send.finish().unwrap();
            conn.closed().await;
        });
        let (cache, n) = receiver.get_with_stats(&entry.path).await?;
        assert_eq!(n, entry.size);
        assert_eq!(fs::read(cache)?, body);
        assert_eq!(fs::read(path)?, b"modified");
        publisher.await?;
        Ok(())
    }

    #[test]
    fn active_transfers_distinguish_identical_files_in_different_folders() {
        let mut peer = Peer {
            id: SecretKey::generate().public(),
            addr: "127.0.0.1:48222".parse().unwrap(),
            share: None,
        };
        assert_eq!(peer.folder_id(), peer.to_string());
        let transfers = Transfers::default();
        let entry = sample_entry(0, 0);
        peer.share = Some([1; 32]);
        let first = transfers.start(&peer.folder_id(), peer.id, &entry, false);
        peer.share = Some([2; 32]);
        let _second = transfers.start(&peer.folder_id(), peer.id, &entry, false);
        let active = transfers.snapshot(Default::default()).active;
        assert_eq!(active[0].folder_id, presence::share_label([1; 32]));
        assert_eq!(active[1].folder_id, presence::share_label([2; 32]));
        first.progress(1, 7);
        first.complete();
        let upload = transfers.start(&peer.folder_id(), peer.id, &entry, true);
        upload.progress(1, 11);
        upload.complete();
        let totals = serde_json::to_value(transfers.snapshot(Default::default())).unwrap();
        assert_eq!(totals["peers"][peer.id.to_string()]["sent"], 11);
        assert_eq!(totals["peers"][peer.id.to_string()]["received"], 7);
        assert_eq!(
            transfers.snapshot(Default::default()).active[0].folder_id,
            peer.folder_id()
        );
    }

    #[tokio::test]
    async fn stale_download_does_not_retry_against_a_different_publisher() {
        let root = tempdir().unwrap();
        let state = root.path().join("receiver");
        let receiver = crate::Receiver::open(&state).unwrap();
        let identity = SecretKey::generate();
        let server = endpoint(identity, Some("127.0.0.1:0".parse().unwrap()))
            .await
            .unwrap();
        let original = Peer {
            id: server.id(),
            addr: server.bound_sockets()[0],
            share: None,
        };
        let entry = sample_entry(0, 3);
        crate::Catalog::open(&state)
            .unwrap()
            .save_index(
                original,
                std::slice::from_ref(&entry),
                None,
                None,
                Vec::new(),
                false,
            )
            .unwrap();

        let (requested, wait_requested) = oneshot::channel();
        let (switched, wait_switched) = oneshot::channel();
        let publisher = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            assert!(matches!(
                read_frame(&mut recv, REQUEST_LIMIT).await.unwrap(),
                Request::File { .. }
            ));
            requested.send(()).unwrap();
            wait_switched.await.unwrap();
            write_frame(
                &mut send,
                &encode(&Response::Stale, RESPONSE_LIMIT).unwrap(),
            )
            .await
            .unwrap();
            send.finish().unwrap();
            conn.closed().await;
        });

        let path = entry.path;
        let download = tokio::spawn({
            let receiver = receiver.clone();
            let path = path.clone();
            async move { receiver.get(&path).await }
        });
        timeout(IO_TIMEOUT, wait_requested).await.unwrap().unwrap();

        let shared = root.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::write(shared.join(&path), b"same path on a different publisher").unwrap();
        let other = crate::Receiver::open(&root.path().join("other")).unwrap();
        let active = other
            .start_share(
                &shared,
                "127.0.0.1:0".parse().unwrap(),
                &[receiver.device_id().unwrap()],
            )
            .await
            .unwrap();
        receiver.sync(&active.info().pairing).await.unwrap();
        switched.send(()).unwrap();

        let error = download.await.unwrap().unwrap_err();
        assert!(
            error.to_string().contains("selected publisher changed"),
            "{error:#}"
        );
        assert_eq!(
            receiver.index().unwrap().unwrap().peer,
            active.info().pairing
        );
        assert!(!receiver.index().unwrap().unwrap().files[0].local);
        publisher.await.unwrap();
        active.stop().await.unwrap();
    }

    #[test]
    fn index_frames_split_at_batch_boundaries() {
        let empty = index_frames(&[]).unwrap();
        assert_eq!(empty.len(), 2);
        assert!(empty[1].is_empty());

        for (count, batches) in [(INDEX_BATCH, 1), (INDEX_BATCH + 1, 2)] {
            let entries: Vec<_> = (0..count).map(|index| sample_entry(index, 8)).collect();
            let frames = index_frames(&entries).unwrap();
            assert_eq!(frames.len(), batches + 2);
            assert!(frames.last().unwrap().is_empty());
            let mut rebuilt = 0;
            for frame in &frames[1..frames.len() - 1] {
                assert!(frame.len() <= RESPONSE_LIMIT);
                let batch: Vec<FileEntry> = serde_json::from_slice(frame).unwrap();
                rebuilt += batch.len();
            }
            assert_eq!(rebuilt, count);
        }
    }

    #[test]
    fn index_larger_than_one_frame_round_trips() {
        let entries: Vec<_> = (0..80_000).map(|index| sample_entry(index, 200)).collect();
        let frames = index_frames(&entries).unwrap();
        assert!(frames.len() > 2);
        let mut payload = 0;
        let mut rebuilt = 0;
        for frame in &frames[1..frames.len() - 1] {
            assert!(frame.len() <= RESPONSE_LIMIT);
            payload += frame.len();
            let batch: Vec<FileEntry> = serde_json::from_slice(frame).unwrap();
            rebuilt += batch.len();
        }
        assert!(
            payload > RESPONSE_LIMIT,
            "构造的索引应超过旧版单帧上限，才能覆盖分页回归"
        );
        assert_eq!(rebuilt, entries.len());
    }

    #[tokio::test]
    async fn stalled_receiver_loses_the_connection() {
        let root = tempdir().unwrap();
        let shared = root.path().join("shared");
        fs::create_dir(&shared).unwrap();
        let size = 64 * 1024 * 1024u64;
        fs::File::create(shared.join("big.bin"))
            .unwrap()
            .set_len(size)
            .unwrap();

        let publisher = crate::Receiver::open(&root.path().join("publisher")).unwrap();
        let identity = SecretKey::generate();
        let allowed = [identity.public().to_string()];
        let active = publisher
            .start_share(&shared, "127.0.0.1:0".parse().unwrap(), &allowed)
            .await
            .unwrap();
        let peer: Peer = active.info().pairing.parse().unwrap();

        let client = endpoint(identity, None).await.unwrap();
        let peers = DirectPeers::default();
        let (conn, _tracked) = connect(&client, peer, &[], &peers, None).await.unwrap();
        let (mut recv, response) = request(&conn, Request::Index).await.unwrap();
        assert!(matches!(response, Response::Index));
        let payload = read_payload(&mut recv, RESPONSE_LIMIT).await.unwrap();
        let entries: Vec<FileEntry> = serde_json::from_slice(&payload).unwrap();
        let entry = entries.into_iter().next().unwrap();

        TEST_TRANSFER_IDLE_MS.store(300, std::sync::atomic::Ordering::Relaxed);
        let (mut recv, response) = request(
            &conn,
            Request::File {
                adaptive: false,
                window: None,
                path: entry.path.clone(),
                hash: entry.hash.clone(),
                blocks: false,
                delta: false,
                offset: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(response, Response::File));

        // 完全不读数据，等发布端在空闲超时后主动断开。
        tokio::time::sleep(Duration::from_secs(1)).await;
        let started = Instant::now();
        let mut total = 0u64;
        let outcome = timeout(Duration::from_secs(5), async {
            let mut buffer = [0u8; 64 * 1024];
            loop {
                match recv.read(&mut buffer).await {
                    Ok(None) | Err(_) => break,
                    Ok(Some(count)) => total += count as u64,
                }
            }
        })
        .await;
        TEST_TRANSFER_IDLE_MS.store(0, std::sync::atomic::Ordering::Relaxed);

        assert!(outcome.is_ok(), "卡住的连接没有被回收");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(total > 0, "读取缓冲数据应能看到服务端已发出内容");
        assert!(total < size, "客户端不读时服务器不应把文件发完");
        active.stop().await.unwrap();
    }

    #[tokio::test]
    async fn bad_delta_is_discarded_and_an_old_publisher_can_send_a_full_file() {
        #[derive(Deserialize)]
        enum LegacyRequest {
            File { path: String, hash: String },
        }

        let root = tempdir().unwrap();
        let size = delta::MIN_FILE_SIZE as usize;
        let old = vec![0; size];
        let basis_path = root.path().join(blake3::hash(&old).to_hex().as_str());
        fs::write(&basis_path, old).unwrap();
        let contents = vec![1_u8; size];
        let mut entry = sample_entry(0, 0);
        entry.size = size as u64;
        entry.hash = blake3::hash(&contents).to_hex().to_string();
        let server = endpoint(SecretKey::generate(), Some("127.0.0.1:0".parse().unwrap()))
            .await
            .unwrap();
        let peer = Peer {
            id: server.id(),
            addr: server.bound_sockets()[0],
            share: None,
        };
        let expected = contents.clone();
        let expected_entry = entry.clone();
        let publisher = tokio::spawn(async move {
            for use_legacy in [false, true, true] {
                let connection = server.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = connection.accept_bi().await.unwrap();
                if use_legacy {
                    let LegacyRequest::File { path, hash } =
                        read_frame(&mut recv, REQUEST_LIMIT).await.unwrap();
                    assert_eq!(path, expected_entry.path);
                    assert_eq!(hash, expected_entry.hash);
                    write_frame(&mut send, &encode(&Response::File, RESPONSE_LIMIT).unwrap())
                        .await
                        .unwrap();
                    send.write_all(&expected).await.unwrap();
                } else {
                    assert!(matches!(
                        read_frame(&mut recv, REQUEST_LIMIT).await.unwrap(),
                        Request::File { delta: true, .. }
                    ));
                    write_frame(
                        &mut send,
                        &encode(&Response::Delta, RESPONSE_LIMIT).unwrap(),
                    )
                    .await
                    .unwrap();
                    read_payload(&mut recv, delta::SIGNATURE_LIMIT)
                        .await
                        .unwrap();
                    // This is a real basis block, but it does not match the indexed target.
                    send.write_u32(delta::COPY_FLAG).await.unwrap();
                    send.write_u32(0).await.unwrap();
                }
                send.finish().unwrap();
                connection.closed().await;
            }
        });

        for _ in 0..2 {
            let (file, bytes) = fetch_file(
                SecretKey::generate(),
                peer,
                &[],
                &entry,
                root.path(),
                &DirectPeers::default(),
                Some(basis_path.clone()),
            )
            .await
            .unwrap();
            assert_eq!(bytes, size as u64);
            assert_eq!(fs::read(file.path()).unwrap(), contents);
        }
        publisher.await.unwrap();
    }
}
