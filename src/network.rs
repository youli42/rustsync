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
    catalog::{Catalog, FileEntry, Share},
    delta, hosts,
    peer::{self, Addresses, Announcement, Replica, Route, ShareId, Stamp, Ticket},
    presence::{self, Group, Report},
    thumbnail,
};
use tokio_stream::StreamExt;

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
}

impl DirectPeers {
    pub(crate) fn watch(&self) -> watch::Receiver<BTreeMap<String, usize>> {
        self.direct.subscribe()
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

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
        Ok(Self {
            id: id.parse().context("invalid device ID")?,
            addr,
            share,
        })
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
    Select {
        share: ShareId,
    },
    Join {
        token: [u8; 32],
    },
    Index,
    ForceIndex,
    Register {
        announcement: Option<Announcement>,
    },
    PeerHello {
        ticket: Ticket,
        announcement: Option<Announcement>,
    },
    WatchPresence {
        ticket: Ticket,
    },
    File {
        path: String,
        hash: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        delta: bool,
    },
    Previews(Vec<String>),
}

#[derive(Serialize, Deserialize)]
enum Response {
    Selected,
    Joined,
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
    File,
    Delta,
    Previews,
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
    timeout(wait, async {
        let len = recv.read_u32().await? as usize;
        ensure!(
            len <= limit,
            "message exceeds the {limit}-byte protocol limit"
        );
        let mut data = vec![0; len];
        recv.read_exact(&mut data).await?;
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

async fn endpoint(identity: SecretKey, bind: Option<SocketAddr>) -> Result<Endpoint> {
    let mut builder = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .secret_key(identity);
    if let Some(addr) = bind {
        builder = builder
            .clear_ip_transports()
            .bind_addr(addr)?
            .alpns(vec![PROTOCOL.to_vec()]);
    }
    builder.bind().await.context("bind RustSync endpoint")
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
    pub origins: Arc<RwLock<BTreeMap<ShareId, Arc<Origin>>>>,
    pub replicas: Arc<RwLock<BTreeSet<PathBuf>>>,
    pub device_name: Arc<RwLock<Option<String>>>,
}

pub(crate) struct Origin {
    pub share: Share,
    access: ShareAccess,
    state: PathBuf,
    namespace: ShareId,
    identity: SecretKey,
    presence: Group,
}

impl Origin {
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
) -> Result<()> {
    let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.accept_bi()).await??;
    let request = read_frame(&mut recv, REQUEST_LIMIT).await?;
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
            return handle_origin(conn, &origin, direct_peers, None, Some(&router.device_name))
                .await;
        }
        return Ok(());
    }
    if !matches!(
        request,
        Request::PeerHello { .. } | Request::WatchPresence { .. }
    ) {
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
            return handle_origin(
                conn,
                &origin,
                direct_peers,
                Some((send, recv, request)),
                Some(&router.device_name),
            )
            .await;
        }
    }
    let state = match &request {
        Request::PeerHello { ticket, .. } | Request::WatchPresence { ticket } => {
            let paths = router.replicas.read().unwrap().clone();
            paths.into_iter().find(|state| {
                Catalog::open(state)
                    .and_then(|catalog| catalog.replica_owner())
                    .is_ok_and(|current| {
                        current.is_some_and(|(_, replica)| replica.ticket.share == ticket.share)
                    })
            })
        }
        _ => None,
    };
    if let Some(state) = state {
        handle_replica(conn, &state, direct_peers, identity, (send, recv, request)).await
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

async fn start_listener(
    identity: SecretKey,
    bind: SocketAddr,
    service: Service,
    direct_peers: DirectPeers,
) -> Result<RunningShare> {
    let endpoint = endpoint(identity.clone(), Some(bind)).await?;
    let bound = endpoint
        .bound_sockets()
        .into_iter()
        .next()
        .context("no bound socket")?;
    let mut local_hosts = Vec::new();
    let addr = if bound.ip().is_unspecified() {
        let mut addresses: Vec<_> = endpoint
            .addr()
            .ip_addrs()
            .copied()
            .filter(|addr| !addr.ip().is_unspecified() && addr.port() == bound.port())
            .collect();
        addresses.sort_by_key(|addr| (addr.ip().is_loopback(), *addr));
        local_hosts.extend(addresses.iter().skip(1).map(|addr| addr.ip().to_string()));
        addresses.first().copied().unwrap_or_else(|| {
            let ip = if bound.is_ipv4() {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            };
            SocketAddr::new(ip, bound.port())
        })
    } else {
        bound
    };
    let peer = Peer {
        id: endpoint.id(),
        addr,
        share: None,
    };
    let (shutdown, stop) = oneshot::channel();
    let worker = tokio::spawn(accept_requests(
        endpoint,
        service,
        direct_peers,
        identity,
        stop,
    ));
    Ok(RunningShare {
        peer,
        bound,
        local_hosts,
        shutdown,
        worker,
    })
}

async fn accept_requests(
    endpoint: Endpoint,
    service: Service,
    direct_peers: DirectPeers,
    identity: SecretKey,
    mut shutdown: oneshot::Receiver<()>,
) {
    let service = Arc::new(service);
    let mut requests = JoinSet::new();
    let mut cleanup = tokio::time::interval(Duration::from_secs(3));
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            _ = cleanup.tick() => direct_peers.presence.maintain(),
            _ = requests.join_next(), if !requests.is_empty() => {}
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                if requests.len() >= 32 + peer::MAX_ROUTES {
                    incoming.refuse();
                    continue;
                }
                let service = service.clone();
                let direct_peers = direct_peers.clone();
                let identity = identity.clone();
                requests.spawn(async move {
                    let result = async {
                        let conn = timeout(IO_TIMEOUT, incoming).await.context("handshake timed out")??;
                        match service.as_ref() {
                            Service::Origin(origin) => handle_origin(conn, origin, &direct_peers, None, None).await,
                            Service::Router(router) => handle_routed(conn, router, &direct_peers, &identity).await,
                        }
                    }.await;
                    if let Err(error) = result {
                        eprintln!("Request ended: {error:#}");
                    }
                });
            }
        }
    }
    endpoint.close().await;
    requests.shutdown().await;
}

/// Serialize scans and revision assignment, including separate processes sharing the same state.
async fn signed_index(origin: Arc<Origin>, force: bool) -> Result<(Vec<FileEntry>, Stamp)> {
    tokio::task::spawn_blocking(move || {
        let _guard = Catalog::lock_origin(&origin.state, origin.namespace)?;
        origin.share.refresh(std::time::Instant::now(), force)?;
        let entries = origin.share.snapshot();
        let digest = peer::digest(&entries)?;
        let revision = Catalog::open(&origin.state)?.origin_revision(origin.namespace, digest)?;
        let stamp = Stamp::issue(&origin.identity, origin.namespace, revision, digest)?;
        Ok((entries, stamp))
    })
    .await
    .context("refresh shared index")?
}

async fn handle_origin(
    conn: Connection,
    origin: &Arc<Origin>,
    direct_peers: &DirectPeers,
    mut first: Option<(SendStream, RecvStream, Request)>,
    device_name: Option<&RwLock<Option<String>>>,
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
        let response = match request {
            Request::Join { token } => {
                if origin.access.permits(device, Some(token)).await? {
                    authorized = true;
                    Response::Joined
                } else {
                    Response::Error("共享码无效、已过期或已被另一台设备使用。".into())
                }
            }
            Request::WatchPresence { ticket } if authorized => {
                ticket.verify(origin.identity.public(), origin.namespace, device)?;
                return serve_presence(send, recv, &origin.presence).await;
            }
            Request::Index | Request::ForceIndex if authorized => {
                tracked.get_or_insert_with(|| {
                    (direct_peers.track(device), origin.presence.track(device))
                });
                let (entries, stamp) =
                    signed_index(origin.clone(), matches!(request, Request::ForceIndex)).await?;
                send_index(send, &entries, None).await?;
                last_stamp = Some(stamp);
                continue;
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
                    device_name.and_then(|name| name.read().unwrap().clone()),
                )?
            }
            Request::PeerHello {
                ticket,
                announcement,
            } if authorized => {
                ticket.verify(origin.identity.public(), origin.namespace, device)?;
                Response::Members(remember_announcement(
                    &origin.state,
                    origin.identity.public(),
                    ticket,
                    announcement,
                )?)
            }
            request @ (Request::File { .. } | Request::Previews(_)) if authorized => {
                tracked.get_or_insert_with(|| {
                    (direct_peers.track(device), origin.presence.track(device))
                });
                handle_content(send, &mut recv, request, Content::Origin(&origin.share)).await?;
                continue;
            }
            _ => Response::Error("此设备尚未获得访问权限，请使用共享码。".into()),
        };
        write_frame(&mut send, &encode(&response, RESPONSE_LIMIT)?).await?;
        send.finish()?;
    }
    Ok(())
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
        replica: Replica { ticket, stamp },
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

async fn handle_replica(
    conn: Connection,
    state: &Path,
    direct_peers: &DirectPeers,
    identity: &SecretKey,
    (mut send, recv, request): (SendStream, RecvStream, Request),
) -> Result<()> {
    let device = conn.remote_id();
    let enrolled = (|| -> Result<(EndpointId, ShareId, Group)> {
        let ticket = match &request {
            Request::PeerHello { ticket, .. } | Request::WatchPresence { ticket } => ticket,
            _ => bail!("a share membership is required"),
        };
        let catalog = Catalog::open(state)?;
        let (origin, replica) = catalog
            .replica_owner()?
            .context("no active shared replica")?;
        let share = replica.ticket.share;
        ticket.verify(origin.id, share, device)?;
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
    let Request::PeerHello {
        ticket,
        announcement,
    } = request
    else {
        return serve_presence(send, recv, &group).await;
    };
    let routes = remember_announcement(state, origin, ticket, announcement)?;
    write_frame(
        &mut send,
        &encode(&Response::Members(routes), RESPONSE_LIMIT)?,
    )
    .await?;
    send.finish()?;
    let mut tracked = None;
    while let Ok(Ok((send, mut recv))) = timeout(IO_TIMEOUT, conn.accept_bi()).await {
        match read_frame(&mut recv, REQUEST_LIMIT).await? {
            Request::Index => {
                tracked.get_or_insert_with(|| (direct_peers.track(device), group.track(device)));
                let state = state.to_owned();
                let (replica, entries) = tokio::task::spawn_blocking(move || {
                    Catalog::open(&state)?.replica_index(share)
                })
                .await??;
                send_index(send, &entries, Some(replica.stamp)).await?;
            }
            request @ (Request::File { .. } | Request::Previews(_)) => {
                tracked.get_or_insert_with(|| (direct_peers.track(device), group.track(device)));
                handle_content(send, &mut recv, request, Content::Replica(state, share)).await?
            }
            _ => bail!("unexpected content request"),
        }
    }
    Ok(())
}

async fn serve_presence(mut send: SendStream, recv: RecvStream, group: &Group) -> Result<()> {
    write_frame(&mut send, &encode(&Response::PresenceReady, REQUEST_LIMIT)?).await?;
    let _ = exchange_presence(send, recv, group).await;
    Ok(())
}

async fn exchange_presence(
    mut send: SendStream,
    mut recv: RecvStream,
    group: &Group,
) -> Result<()> {
    let (snapshot, mut changes) = group.subscribe();
    let outgoing = async {
        for report in snapshot {
            write_frame(&mut send, &encode(&report, REQUEST_LIMIT)?).await?;
        }
        let mut keepalive = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                _ = keepalive.tick() => write_frame(&mut send, b"null").await?,
                report = changes.recv() => match report {
                    Ok(report) => write_frame(&mut send, &encode(&report, REQUEST_LIMIT)?).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let (latest, subscription) = group.subscribe();
                        changes = subscription;
                        for report in latest {
                            write_frame(&mut send, &encode(&report, REQUEST_LIMIT)?).await?;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                },
            }
        }
    };
    let incoming = async {
        loop {
            let report: Option<Report> =
                read_frame_within(&mut recv, REQUEST_LIMIT, Duration::from_secs(30)).await?;
            if let Some(report) = report {
                group.receive(report)?;
            }
        }
    };
    tokio::select! { result = outgoing => result, result = incoming => result }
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
async fn copy_file(mut file: impl AsyncRead + Unpin, send: &mut SendStream) -> Result<u64> {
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
    }
    Ok(copied)
}

async fn send_delta(
    file: impl AsyncRead + Unpin,
    size: u64,
    send: &mut SendStream,
    recv: &mut RecvStream,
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
        } else {
            write_frame(send, &chunk.data).await?;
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
    Origin(&'a Share),
    Replica(&'a Path, ShareId),
}

async fn handle_content(
    mut send: SendStream,
    recv: &mut RecvStream,
    request: Request,
    content: Content<'_>,
) -> Result<()> {
    match request {
        Request::Previews(hashes) => {
            ensure!(
                (1..=PREVIEW_BATCH).contains(&hashes.len()),
                "invalid thumbnail batch size"
            );
            let previews = match content {
                Content::Origin(share) => hashes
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
        Request::File { path, hash, delta } => {
            let source = match content {
                Content::Origin(share) => share
                    .entry(&path, &hash)
                    .ok_or_else(|| anyhow::Error::from(StaleFile))
                    .and_then(|entry| share.open(&entry).map(|file| (entry, file))),
                Content::Replica(state, share) => {
                    let state = state.to_owned();
                    tokio::task::spawn_blocking(move || {
                        Catalog::open(&state)?.replica_file(share, &path, &hash)
                    })
                    .await?
                }
            };
            match source {
                Ok((entry, file)) if delta && entry.size >= delta::MIN_FILE_SIZE => {
                    write_frame(&mut send, &encode(&Response::Delta, RESPONSE_LIMIT)?).await?;
                    let file = tokio::fs::File::from_std(file).take(entry.size);
                    send_delta(file, entry.size, &mut send, recv).await?;
                }
                Ok((entry, file)) => {
                    write_frame(&mut send, &encode(&Response::File, RESPONSE_LIMIT)?).await?;
                    let file = tokio::fs::File::from_std(file).take(entry.size);
                    let copied = copy_file(file, &mut send).await?;
                    if copied != entry.size {
                        // 让客户端看到干净的流结束，从而按"版本过期"处理并重试。
                        let _ = send.finish();
                        bail!("indexed file was truncated during transfer");
                    }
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

async fn connect(
    endpoint: &Endpoint,
    peer: Peer,
    predefined_hosts: &[String],
    direct_peers: &DirectPeers,
) -> Result<(Connection, DirectConnection)> {
    let conn = dial(endpoint, peer, predefined_hosts).await?;
    let tracked = direct_peers.track(conn.remote_id());
    Ok((conn, tracked))
}

async fn dial(endpoint: &Endpoint, peer: Peer, predefined_hosts: &[String]) -> Result<Connection> {
    let mut addr = EndpointAddr::new(peer.id).with_ip_addr(peer.addr);
    for resolved in hosts::resolve(predefined_hosts, peer.addr.port()).await {
        addr = addr.with_ip_addr(resolved);
    }
    let conn = timeout(IO_TIMEOUT, endpoint.connect(addr, PROTOCOL))
        .await
        .context("connection timed out")?
        .with_context(|| format!("connect to {peer}"))?;
    if let Some(share) = peer.share {
        match request(&conn, Request::Select { share }).await?.1 {
            Response::Selected => {}
            Response::Error(message) => bail!("{message}"),
            _ => bail!("publisher did not select the shared folder"),
        }
    }
    Ok(conn)
}

pub(crate) async fn follow_presence(
    identity: SecretKey,
    peer: Peer,
    hosts: Vec<String>,
    ticket: Ticket,
    group: Group,
) -> Result<()> {
    let endpoint = endpoint(identity, None).await?;
    let result = async {
        let conn = timeout(Duration::from_secs(2), dial(&endpoint, peer, &hosts)).await??;
        let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
        write_frame(
            &mut send,
            &encode(&Request::WatchPresence { ticket }, REQUEST_LIMIT)?,
        )
        .await?;
        ensure!(
            matches!(
                read_frame::<Response>(&mut recv, REQUEST_LIMIT).await?,
                Response::PresenceReady
            ),
            "peer did not accept presence subscription"
        );
        exchange_presence(send, recv, &group).await
    }
    .await;
    endpoint.close().await;
    result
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
    pub entries: Vec<FileEntry>,
    pub replica: Option<Replica>,
}

pub(crate) struct IndexOptions {
    pub token: Option<[u8; 32]>,
    pub force: bool,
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
        let (conn, _tracked) = connect(&endpoint, peer, predefined_hosts, direct_peers).await?;
        if let Some(token) = options.token {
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
        let (recv, response) = request_within(&conn, index, INDEX_TIMEOUT).await?;
        match response {
            Response::Index => {}
            Response::Error(message) => bail!("publisher: {message}"),
            _ => bail!("expected a directory index"),
        }
        let entries = read_index(recv).await?;
        cache_previews(&conn, &entries, state).await;
        let announcement = listen
            .map(|addr| Announcement::new(&identity, peer.id, addr))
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
                replica.stamp.verify(peer.id, share, &entries)?;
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
        Ok(FetchedIndex { entries, replica })
    }
    .await;
    endpoint.close().await;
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
    }
}

pub(crate) struct ReplicaClient<'a> {
    pub identity: SecretKey,
    pub origin: Peer,
    pub replica: Replica,
    pub listen: Option<Addresses>,
    pub state: &'a Path,
    pub direct_peers: &'a DirectPeers,
}

impl ReplicaClient<'_> {
    pub fn candidates(&self) -> Result<Vec<Peer>> {
        Ok(Catalog::open(self.state)?
            .routes(self.replica.ticket.share)?
            .into_iter()
            .filter(|route| {
                route.ticket.member != self.identity.public()
                    && route.ticket.member != self.origin.id
                    && route
                        .verify(self.origin.id, self.replica.ticket.share)
                        .is_ok()
            })
            .map(|route| Peer {
                id: route.ticket.member,
                addr: route.announcement.addresses.address,
                share: None,
            })
            .collect())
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
        let mut peers = self.candidates()?;
        peers.sort_unstable_by_key(|peer| peer.id);
        let mut targets = vec![(self.origin, hosts)];
        for peer in peers {
            targets.push((peer, self.alternatives(peer)?));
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
        let alternatives = if peer.id == self.origin.id {
            hosts.to_vec()
        } else {
            self.alternatives(peer)?
        };
        let conn = timeout(Duration::from_secs(2), dial(endpoint, peer, &alternatives))
            .await
            .context("peer connection timed out")??;
        let announcement = self
            .listen
            .clone()
            .map(|addr| Announcement::new(&self.identity, self.origin.id, addr))
            .transpose()?;
        let (_, response) = request(
            &conn,
            Request::PeerHello {
                ticket: self.replica.ticket.clone(),
                announcement,
            },
        )
        .await?;
        let Response::Members(routes) = response else {
            bail!("peer rejected share membership")
        };
        Catalog::open(self.state)?.remember_routes(
            self.origin.id,
            self.replica.ticket.share,
            &routes,
        )?;
        Ok(conn)
    }

    pub async fn announce(&self, hosts: &[String], offset: usize) -> Result<()> {
        let endpoint = endpoint(self.identity.clone(), None).await?;
        let result = async {
            let _ = self.connect(&endpoint, self.origin, hosts).await;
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
        endpoint.close().await;
        result
    }

    pub async fn index(&self, peer: Peer) -> Result<FetchedIndex> {
        let endpoint = endpoint(self.identity.clone(), None).await?;
        let result = async {
            let conn = self.connect(&endpoint, peer, &[]).await?;
            let _tracked = (
                self.direct_peers.track(peer.id),
                self.group()?.track(peer.id),
            );
            let (recv, response) = request_within(&conn, Request::Index, INDEX_TIMEOUT).await?;
            let Response::PeerIndex(stamp) = response else {
                bail!("peer did not provide a signed index")
            };
            ensure!(
                stamp.revision >= self.replica.stamp.revision,
                "peer index is older than the local index"
            );
            let entries = read_index(recv).await?;
            stamp.verify(self.origin.id, self.replica.ticket.share, &entries)?;
            cache_previews(&conn, &entries, self.state).await;
            Ok(FetchedIndex {
                entries,
                replica: Some(Replica {
                    ticket: self.replica.ticket.clone(),
                    stamp,
                }),
            })
        }
        .await;
        endpoint.close().await;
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
            let _tracked = (self.direct_peers.track(peer.id), group.track(peer.id));
            if let Some(file) = transfer_file(&conn, entry, &cache, basis, &mut downloaded).await? {
                return Ok(file);
            }
            conn.close(0u32.into(), b"retrying whole file");
            let conn = self.connect(&endpoint, peer, &[]).await?;
            transfer_file(&conn, entry, &cache, None, &mut downloaded)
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
    let endpoint = endpoint(identity, None).await?;
    let mut downloaded = 0;
    let result = async {
        let (conn, _tracked) = connect(&endpoint, peer, predefined_hosts, direct_peers).await?;
        match transfer_file(&conn, entry, &cache, basis, &mut downloaded).await? {
            Some(file) => Ok(file),
            None => {
                conn.close(0u32.into(), b"retrying whole file");
                let (conn, _tracked) =
                    connect(&endpoint, peer, predefined_hosts, direct_peers).await?;
                transfer_file(&conn, entry, &cache, None, &mut downloaded)
                    .await?
                    .context("expected whole file")
            }
        }
    }
    .await;
    endpoint.close().await;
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
    entry: &FileEntry,
    cache: &Path,
    mut basis: Option<delta::Basis>,
    downloaded: &mut u64,
) -> Result<Option<NamedTempFile>> {
    let request_file = Request::File {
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
        Response::File => Ok(Some(
            receive_file(&mut recv, entry, cache, None, downloaded).await?,
        )),
        Response::Delta => {
            let basis = basis
                .as_mut()
                .context("publisher sent an unsolicited delta")?;
            let result = async {
                write_frame(&mut send, basis.signature()).await?;
                send.finish()?;
                receive_file(&mut recv, entry, cache, Some(basis), downloaded).await
            }
            .await;
            match result {
                Ok(file) => Ok(Some(file)),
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

async fn receive_file(
    recv: &mut RecvStream,
    entry: &FileEntry,
    cache: &Path,
    mut basis: Option<&mut delta::Basis>,
    downloaded: &mut u64,
) -> Result<NamedTempFile> {
    let temporary = NamedTempFile::new_in(cache)?;
    let mut output = tokio::fs::File::from_std(temporary.as_file().try_clone()?);
    let mut hasher = blake3::Hasher::new();
    let mut reconstructed = 0;
    let mut buffer = vec![
        0;
        basis
            .as_ref()
            .map_or(TRANSFER_CHUNK, |basis| basis.max_chunk)
    ];
    loop {
        let count = if let Some(basis) = &mut basis {
            read_delta_block(recv, basis, &mut buffer, downloaded).await?
        } else {
            let count = timeout(IO_TIMEOUT, recv.read(&mut buffer))
                .await
                .context("file transfer stalled")??;
            *downloaded = downloaded.saturating_add(count.unwrap_or(0) as u64);
            count
        };
        let Some(count) = count else { break };
        reconstructed += count as u64;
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
            mtime: None,
            created: None,
        }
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
            .save_index(original, std::slice::from_ref(&entry), None, None)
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
        let (conn, _tracked) = connect(&client, peer, &[], &peers).await.unwrap();
        let (mut recv, response) = request(&conn, Request::Index).await.unwrap();
        assert!(matches!(response, Response::Index));
        let payload = read_payload(&mut recv, RESPONSE_LIMIT).await.unwrap();
        let entries: Vec<FileEntry> = serde_json::from_slice(&payload).unwrap();
        let entry = entries.into_iter().next().unwrap();

        TEST_TRANSFER_IDLE_MS.store(300, std::sync::atomic::Ordering::Relaxed);
        let (mut recv, response) = request(
            &conn,
            Request::File {
                path: entry.path.clone(),
                hash: entry.hash.clone(),
                delta: false,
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
