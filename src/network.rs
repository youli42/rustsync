use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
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
    sync::{oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

use crate::{
    catalog::{Catalog, FileEntry, Share},
    hosts, thumbnail,
};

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
pub(crate) struct DirectPeers(watch::Sender<BTreeMap<String, usize>>);

impl DirectPeers {
    pub(crate) fn watch(&self) -> watch::Receiver<BTreeMap<String, usize>> {
        self.0.subscribe()
    }

    fn track(&self, id: EndpointId) -> DirectConnection {
        let id = id.to_string();
        self.0.send_if_modified(|peers| {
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
        self.peers.0.send_if_modified(|peers| {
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
    addr: SocketAddr,
}

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.id, self.addr)
    }
}

impl FromStr for Peer {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let (id, addr) = s.split_once('@').context("expected device-id@ip:port")?;
        let addr: SocketAddr = addr.parse().context("invalid peer socket address")?;
        ensure!(
            !addr.ip().is_unspecified() && addr.port() != 0,
            "peer needs a reachable IP and port"
        );
        Ok(Self {
            id: id.parse().context("invalid device ID")?,
            addr,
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
    Join { token: [u8; 32] },
    Index,
    File { path: String, hash: String },
    Previews(Vec<String>),
}

#[derive(Serialize, Deserialize)]
enum Response {
    Joined,
    /// 后面跟若干批文件和一条空帧作为结束标记。
    Index,
    File,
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
) -> Result<RunningShare> {
    let endpoint = endpoint(identity, Some(bind)).await?;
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
    };
    let (shutdown, stop) = oneshot::channel();
    let worker = tokio::spawn(accept_requests(endpoint, share, access, direct_peers, stop));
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
    share: Share,
    access: ShareAccess,
    direct_peers: DirectPeers,
    mut shutdown: oneshot::Receiver<()>,
) {
    let share = Arc::new(share);
    let access = Arc::new(access);
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            _ = requests.join_next(), if !requests.is_empty() => {}
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                if requests.len() >= 32 {
                    incoming.refuse();
                    continue;
                }
                let (share, access) = (share.clone(), access.clone());
                let direct_peers = direct_peers.clone();
                requests.spawn(async move {
                    let result = async {
                        let conn = timeout(IO_TIMEOUT, incoming).await.context("handshake timed out")??;
                        handle_connection(conn, &access, &share, &direct_peers).await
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

/// 每次取索引前先核对共享目录，文件改动不需要重启发布端。
/// 同时到达的多个索引请求只跑一次扫描，其余复用结果。
async fn refreshed_entries(share: &Arc<Share>) -> Result<Vec<FileEntry>> {
    let share = share.clone();
    let requested_at = std::time::Instant::now();
    tokio::task::spawn_blocking(move || -> Result<Vec<FileEntry>> {
        share.refresh_since(requested_at)?;
        Ok(share.snapshot())
    })
    .await
    .context("refresh shared index")?
}

async fn handle_connection(
    conn: Connection,
    access: &ShareAccess,
    share: &Arc<Share>,
    direct_peers: &DirectPeers,
) -> Result<()> {
    let device = conn.remote_id();
    let mut tracked = access
        .permits(device, None)
        .await?
        .then(|| direct_peers.track(device));
    while let Ok(Ok((mut send, mut recv))) = timeout(IO_TIMEOUT, conn.accept_bi()).await {
        let request = read_frame(&mut recv, REQUEST_LIMIT).await?;
        let response = match request {
            Request::Join { token } => {
                if access.permits(device, Some(token)).await? {
                    tracked.get_or_insert_with(|| direct_peers.track(device));
                    Response::Joined
                } else {
                    Response::Error("共享码无效、已过期或已被另一台设备使用。".into())
                }
            }
            request if tracked.is_some() => {
                handle_request(send, request, share).await?;
                continue;
            }
            _ => Response::Error("此设备尚未获得访问权限，请使用共享码。".into()),
        };
        write_frame(&mut send, &encode(&response, RESPONSE_LIMIT)?).await?;
        send.finish()?;
    }
    Ok(())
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

async fn handle_request(mut send: SendStream, request: Request, share: &Arc<Share>) -> Result<()> {
    match request {
        Request::Join { .. } => bail!("share enrollment is handled by the connection"),
        Request::Index => {
            let entries = refreshed_entries(share).await?;
            for frame in index_frames(&entries)? {
                write_frame(&mut send, &frame).await?;
            }
        }
        Request::Previews(hashes) => {
            ensure!(
                (1..=PREVIEW_BATCH).contains(&hashes.len()),
                "invalid thumbnail batch size"
            );
            let previews = hashes
                .iter()
                .map(|hash| share.preview(hash))
                .collect::<Result<Vec<_>>>();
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
        Request::File { path, hash } => {
            let source = share
                .entry(&path, &hash)
                .ok_or_else(|| anyhow::Error::from(StaleFile))
                .and_then(|entry| share.open(&entry).map(|file| (entry, file)));
            match source {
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
    let mut addr = EndpointAddr::new(peer.id).with_ip_addr(peer.addr);
    for resolved in hosts::resolve(predefined_hosts, peer.addr.port()).await {
        addr = addr.with_ip_addr(resolved);
    }
    let conn = timeout(IO_TIMEOUT, endpoint.connect(addr, PROTOCOL))
        .await
        .context("connection timed out")?
        .with_context(|| format!("connect to {peer}"))?;
    let tracked = direct_peers.track(conn.remote_id());
    Ok((conn, tracked))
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

pub(crate) async fn fetch_index(
    identity: SecretKey,
    peer: Peer,
    predefined_hosts: &[String],
    token: Option<[u8; 32]>,
    state: &Path,
    direct_peers: &DirectPeers,
) -> Result<Vec<FileEntry>> {
    let endpoint = endpoint(identity, None).await?;
    let result = async {
        let (conn, _tracked) = connect(&endpoint, peer, predefined_hosts, direct_peers).await?;
        if let Some(token) = token {
            match request(&conn, Request::Join { token }).await?.1 {
                Response::Joined => {}
                Response::Error(message) => bail!("{message}"),
                _ => bail!("publisher does not support share codes"),
            }
        }
        let (mut recv, response) = request_within(&conn, Request::Index, INDEX_TIMEOUT).await?;
        match response {
            Response::Index => {}
            Response::Error(message) => bail!("publisher: {message}"),
            _ => bail!("expected a directory index"),
        }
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
        let previews: BTreeSet<_> = entries
            .iter()
            .filter_map(|entry| entry.preview_hash.as_ref())
            .collect();
        let missing: Vec<_> = previews
            .into_iter()
            .filter(|hash| thumbnail::read(state, hash).is_err())
            .cloned()
            .collect();
        for batch in missing.chunks(PREVIEW_BATCH) {
            // 缩略图是可再生的附属数据，缺失或损坏不应该连累索引落库。
            match fetch_previews(&conn, batch, state).await {
                Ok(false) if batch.len() > 1 => {
                    // v2 发布端在任意一张缩略图不可用时会拒绝整批。
                    for hash in batch {
                        if let Err(error) =
                            fetch_previews(&conn, std::slice::from_ref(hash), state).await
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
        // 没拿到的缩略图不能继续标记为“有预览”，否则 UI 会一直报损坏。
        if !missing.is_empty() {
            let unavailable: BTreeSet<_> = missing
                .into_iter()
                .filter(|hash| thumbnail::read(state, hash).is_err())
                .collect();
            for entry in &mut entries {
                if entry
                    .preview_hash
                    .as_ref()
                    .is_some_and(|hash| unavailable.contains(hash))
                {
                    entry.preview_hash = None;
                }
            }
        }
        Ok(entries)
    }
    .await;
    endpoint.close().await;
    result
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
) -> Result<NamedTempFile> {
    let cache = state.join("cache");
    fs::create_dir_all(&cache)?;
    let endpoint = endpoint(identity, None).await?;
    let result = async {
        let (conn, _tracked) = connect(&endpoint, peer, predefined_hosts, direct_peers).await?;
        let request_file = Request::File {
            path: entry.path.clone(),
            hash: entry.hash.clone(),
        };
        let (mut recv, response) = request(&conn, request_file).await?;
        match response {
            Response::File => {}
            // 发布端已经没有这个版本：让上层刷新索引后重试。
            Response::Stale => return Err(StaleFile.into()),
            Response::Error(message) => bail!("publisher: {message}"),
            _ => bail!("expected file contents"),
        }
        let temporary = NamedTempFile::new_in(&cache)?;
        let mut output = tokio::fs::File::from_std(temporary.as_file().try_clone()?);
        let mut hasher = blake3::Hasher::new();
        let mut received = 0;
        let mut buffer = vec![0; 64 * 1024];
        while let Some(count) = timeout(IO_TIMEOUT, recv.read(&mut buffer))
            .await
            .context("file transfer stalled")??
        {
            received += count as u64;
            if received > entry.size {
                return Err(StaleFile.into());
            }
            let bytes = &buffer[..count];
            hasher.update(bytes);
            output.write_all(bytes).await?;
        }
        if received != entry.size || hasher.finalize().to_hex().as_str() != entry.hash {
            return Err(StaleFile.into());
        }
        output.flush().await?;
        output.sync_all().await?;
        drop(output);
        Ok(temporary)
    }
    .await;
    endpoint.close().await;
    result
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
        };
        let entry = sample_entry(0, 3);
        crate::Catalog::open(&state)
            .unwrap()
            .save_index(original, std::slice::from_ref(&entry), None)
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
}
