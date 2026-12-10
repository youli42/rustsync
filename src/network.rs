use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    net::SocketAddr,
    path::Path,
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
    catalog::{FileEntry, Share},
    thumbnail,
};

const PROTOCOL: &[u8] = b"rustsync/1";
const REQUEST_LIMIT: usize = 16 * 1024;
const RESPONSE_LIMIT: usize = 16 * 1024 * 1024;
const PREVIEW_BATCH: usize = 16;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// 单次传输的最低保证速率：低于这个速度的连接会被判定为卡住。
const TRANSFER_MIN_RATE: u64 = 64 * 1024;
const TRANSFER_MIN_DEADLINE: Duration = Duration::from_secs(30);
const TRANSFER_MAX_DEADLINE: Duration = Duration::from_secs(6 * 60 * 60);
const TRANSFER_CHUNK: usize = 64 * 1024;

#[cfg(test)]
static TEST_TRANSFER_DEADLINE_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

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

#[derive(Clone, Copy, Debug)]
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

#[derive(Serialize, Deserialize)]
enum Request {
    Index,
    File { path: String, hash: String },
    Previews(Vec<String>),
}

#[derive(Serialize, Deserialize)]
enum Response {
    Index(Vec<FileEntry>),
    File,
    Previews,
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

async fn read_payload(recv: &mut RecvStream, limit: usize) -> Result<Vec<u8>> {
    timeout(IO_TIMEOUT, async {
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

async fn read_frame<T: DeserializeOwned>(recv: &mut RecvStream, limit: usize) -> Result<T> {
    Ok(serde_json::from_slice(&read_payload(recv, limit).await?)?)
}

async fn endpoint(identity: SecretKey, bind: Option<SocketAddr>) -> Result<Endpoint> {
    let mut builder = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .secret_key(identity);
    if let Some(addr) = bind {
        ensure!(
            !addr.ip().is_unspecified(),
            "bind to a specific LAN or loopback IP to publish a pairing address"
        );
        builder = builder
            .clear_ip_transports()
            .bind_addr(addr)?
            .alpns(vec![PROTOCOL.to_vec()]);
    }
    builder.bind().await.context("bind RustSync endpoint")
}

pub(crate) struct RunningShare {
    pub peer: Peer,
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

pub(crate) async fn start_share(
    identity: SecretKey,
    bind: SocketAddr,
    allowed: Vec<EndpointId>,
    share: Share,
    direct_peers: DirectPeers,
) -> Result<RunningShare> {
    let index = encode(
        &Response::Index(share.entries.values().cloned().collect()),
        RESPONSE_LIMIT,
    )?;
    let endpoint = endpoint(identity, Some(bind)).await?;
    let addr = endpoint
        .bound_sockets()
        .into_iter()
        .next()
        .context("no bound socket")?;
    let peer = Peer {
        id: endpoint.id(),
        addr,
    };
    let (shutdown, stop) = oneshot::channel();
    let worker = tokio::spawn(accept_requests(
        endpoint,
        share,
        index,
        allowed,
        direct_peers,
        stop,
    ));
    Ok(RunningShare {
        peer,
        shutdown,
        worker,
    })
}

async fn accept_requests(
    endpoint: Endpoint,
    share: Share,
    index: Vec<u8>,
    allowed: Vec<EndpointId>,
    direct_peers: DirectPeers,
    mut shutdown: oneshot::Receiver<()>,
) {
    let share = Arc::new(share);
    let index = Arc::new(index);
    let allowed = Arc::new(allowed);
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
                let (share, index, allowed) = (share.clone(), index.clone(), allowed.clone());
                let direct_peers = direct_peers.clone();
                requests.spawn(async move {
                    let result = async {
                        let conn = timeout(IO_TIMEOUT, incoming).await.context("handshake timed out")??;
                        handle_connection(conn, &allowed, &share, &index, &direct_peers).await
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

async fn handle_connection(
    conn: Connection,
    allowed: &[EndpointId],
    share: &Share,
    index: &[u8],
    direct_peers: &DirectPeers,
) -> Result<()> {
    if !allowed.contains(&conn.remote_id()) {
        conn.close(1u32.into(), b"device is not authorized");
        return Ok(());
    }

    let _connection = direct_peers.track(conn.remote_id());
    while let Ok(Ok((send, recv))) = timeout(IO_TIMEOUT, conn.accept_bi()).await {
        handle_request(send, recv, share, index).await?;
    }
    Ok(())
}

fn transfer_deadline(size: u64) -> Duration {
    #[cfg(test)]
    {
        let override_ms = TEST_TRANSFER_DEADLINE_MS.load(std::sync::atomic::Ordering::Relaxed);
        if override_ms > 0 {
            return Duration::from_millis(override_ms);
        }
    }
    Duration::from_secs(size / TRANSFER_MIN_RATE)
        .clamp(TRANSFER_MIN_DEADLINE, TRANSFER_MAX_DEADLINE)
}

/// 逐块发送并给整次传输设总期限，避免一个不读数据的接收端长期占住连接。
async fn copy_file(
    mut file: impl AsyncRead + Unpin,
    send: &mut SendStream,
    size: u64,
) -> Result<u64> {
    let deadline = transfer_deadline(size);
    timeout(deadline, async move {
        let mut buffer = vec![0; TRANSFER_CHUNK];
        let mut copied = 0u64;
        loop {
            let count = timeout(IO_TIMEOUT, file.read(&mut buffer))
                .await
                .context("reading shared file timed out")??;
            if count == 0 {
                break;
            }
            copied += count as u64;
            timeout(IO_TIMEOUT, send.write_all(&buffer[..count]))
                .await
                .context("sending file data timed out")??;
        }
        Ok::<_, anyhow::Error>(copied)
    })
    .await
    .context("file transfer exceeded its deadline")?
}

async fn handle_request(
    mut send: SendStream,
    mut recv: RecvStream,
    share: &Share,
    index: &[u8],
) -> Result<()> {
    match read_frame(&mut recv, REQUEST_LIMIT).await? {
        Request::Index => write_frame(&mut send, index).await?,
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
            let entry = share.entries.get(&path).filter(|entry| entry.hash == hash);
            let source = entry.and_then(|entry| share.open(entry).ok().map(|file| (entry, file)));
            if let Some((entry, file)) = source {
                write_frame(&mut send, &encode(&Response::File, RESPONSE_LIMIT)?).await?;
                let file = tokio::fs::File::from_std(file).take(entry.size);
                let copied = copy_file(file, &mut send, entry.size).await?;
                ensure!(
                    copied == entry.size,
                    "indexed file was truncated during transfer"
                );
            } else {
                let reply = Response::Error("file version unavailable; restart the publisher if it changed, then sync again".into());
                write_frame(&mut send, &encode(&reply, RESPONSE_LIMIT)?).await?;
            }
        }
    }
    send.finish()?;
    Ok(())
}

async fn connect(
    endpoint: &Endpoint,
    peer: Peer,
    direct_peers: &DirectPeers,
) -> Result<(Connection, DirectConnection)> {
    let addr = EndpointAddr::new(peer.id).with_ip_addr(peer.addr);
    let conn = timeout(IO_TIMEOUT, endpoint.connect(addr, PROTOCOL))
        .await
        .with_context(|| format!("connection timed out: {}", peer.addr))??;
    let tracked = direct_peers.track(conn.remote_id());
    Ok((conn, tracked))
}

async fn request(conn: &Connection, request: Request) -> Result<(RecvStream, Response)> {
    let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
    write_frame(&mut send, &encode(&request, REQUEST_LIMIT)?).await?;
    send.finish()?;
    let response = read_frame(&mut recv, RESPONSE_LIMIT).await?;
    if let Response::Error(message) = response {
        bail!("publisher: {message}");
    }
    Ok((recv, response))
}

pub(crate) async fn fetch_index(
    identity: SecretKey,
    peer: Peer,
    state: &Path,
    direct_peers: &DirectPeers,
) -> Result<Vec<FileEntry>> {
    let endpoint = endpoint(identity, None).await?;
    let result = async {
        let (_, response) = {
            let (conn, _tracked) = connect(&endpoint, peer, direct_peers).await?;
            request(&conn, Request::Index).await?
        };
        let Response::Index(entries) = response else {
            bail!("expected a directory index")
        };
        for entry in &entries {
            entry.validate()?;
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
        if missing.is_empty() {
            return Ok(entries);
        }
        let (conn, _tracked) = connect(&endpoint, peer, direct_peers).await?;
        for batch in missing.chunks(PREVIEW_BATCH) {
            // 缩略图是可再生的附属数据，缺失或损坏不应该连累索引落库。
            if let Err(error) = fetch_previews(&conn, batch, state).await {
                eprintln!("Skipped {} thumbnail(s): {error:#}", batch.len());
            }
        }
        Ok(entries)
    }
    .await;
    endpoint.close().await;
    result
}

async fn fetch_previews(conn: &Connection, batch: &[String], state: &Path) -> Result<()> {
    let (mut recv, response) = request(conn, Request::Previews(batch.to_vec())).await?;
    ensure!(
        matches!(response, Response::Previews),
        "expected a batch of thumbnails"
    );
    for hash in batch {
        let data = read_payload(&mut recv, thumbnail::MAX_BYTES).await?;
        thumbnail::store(state, hash, &data)?;
    }
    Ok(())
}

pub(crate) async fn fetch_file(
    identity: SecretKey,
    peer: Peer,
    entry: &FileEntry,
    state: &Path,
    direct_peers: &DirectPeers,
) -> Result<NamedTempFile> {
    let cache = state.join("cache");
    fs::create_dir_all(&cache)?;
    let endpoint = endpoint(identity, None).await?;
    let result = async {
        let (conn, _tracked) = connect(&endpoint, peer, direct_peers).await?;
        let request_file = Request::File {
            path: entry.path.clone(),
            hash: entry.hash.clone(),
        };
        let (mut recv, response) = request(&conn, request_file).await?;
        ensure!(matches!(response, Response::File), "expected file contents");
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
            ensure!(
                received <= entry.size,
                "received more bytes than the indexed file size"
            );
            let bytes = &buffer[..count];
            hasher.update(bytes);
            output.write_all(bytes).await?;
        }
        ensure!(received == entry.size, "received an incomplete file");
        ensure!(
            hasher.finalize().to_hex().as_str() == entry.hash,
            "file hash mismatch; restart the publisher and sync again if the source changed"
        );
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

    #[tokio::test]
    async fn transfer_deadline_covers_slow_and_stalled_receivers() {
        assert_eq!(transfer_deadline(0), TRANSFER_MIN_DEADLINE);
        assert_eq!(
            transfer_deadline(16 * 1024 * 1024),
            Duration::from_secs(256)
        );
        assert_eq!(
            transfer_deadline(64 * 1024 * 1024 * 1024),
            TRANSFER_MAX_DEADLINE
        );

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
        let (conn, _tracked) = connect(&client, peer, &peers).await.unwrap();
        let (_, response) = request(&conn, Request::Index).await.unwrap();
        let Response::Index(entries) = response else {
            panic!("expected an index response");
        };
        let entry = entries.into_iter().next().unwrap();

        TEST_TRANSFER_DEADLINE_MS.store(300, std::sync::atomic::Ordering::Relaxed);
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

        // 完全不读数据，等发布端在总期限后主动断开。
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
        TEST_TRANSFER_DEADLINE_MS.store(0, std::sync::atomic::Ordering::Relaxed);

        assert!(outcome.is_ok(), "卡住的连接没有被回收");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(total < size, "客户端不读时服务器不应把文件发完");
        active.stop().await.unwrap();
    }
}
