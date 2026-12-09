use std::{
    fmt, fs,
    net::SocketAddr,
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
    io::{self, AsyncReadExt, AsyncWriteExt},
    sync::Semaphore,
    time::timeout,
};

use crate::catalog::{FileEntry, Share};

const PROTOCOL: &[u8] = b"rustsync/1";
const REQUEST_LIMIT: usize = 16 * 1024;
const RESPONSE_LIMIT: usize = 16 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);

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
}

#[derive(Serialize, Deserialize)]
enum Response {
    Index(Vec<FileEntry>),
    File,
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

async fn read_frame<T: DeserializeOwned>(recv: &mut RecvStream, limit: usize) -> Result<T> {
    timeout(IO_TIMEOUT, async {
        let len = recv.read_u32().await? as usize;
        ensure!(
            len <= limit,
            "message exceeds the {limit}-byte protocol limit"
        );
        let mut data = vec![0; len];
        recv.read_exact(&mut data).await?;
        Ok(serde_json::from_slice(&data)?)
    })
    .await
    .context("receiving protocol message timed out")?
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

pub(crate) async fn serve(
    identity: SecretKey,
    bind: SocketAddr,
    allowed: Vec<EndpointId>,
    share: Share,
) -> Result<()> {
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
    let share = Arc::new(share);
    let index = Arc::new(index);
    let allowed = Arc::new(allowed);
    let slots = Arc::new(Semaphore::new(32));
    println!("{peer}");
    eprintln!(
        "Sharing {} indexed file(s). Press Ctrl+C to stop.",
        share.entries.len()
    );

    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            result = &mut shutdown => { result?; break; }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let (share, index, allowed) = (share.clone(), index.clone(), allowed.clone());
                tokio::spawn(async move {
                    let _slot = slot;
                    let result = async {
                        let conn = timeout(IO_TIMEOUT, incoming).await.context("handshake timed out")??;
                        handle_connection(conn, &allowed, &share, &index).await
                    }.await;
                    if let Err(error) = result {
                        eprintln!("Request ended: {error:#}");
                    }
                });
            }
        }
    }
    endpoint.close().await;
    Ok(())
}

async fn handle_connection(
    conn: Connection,
    allowed: &[EndpointId],
    share: &Share,
    index: &[u8],
) -> Result<()> {
    if !allowed.contains(&conn.remote_id()) {
        conn.close(1u32.into(), b"device is not authorized");
        return Ok(());
    }

    let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.accept_bi()).await??;
    match read_frame(&mut recv, REQUEST_LIMIT).await? {
        Request::Index => write_frame(&mut send, index).await?,
        Request::File { path, hash } => {
            let entry = share.entries.get(&path).filter(|entry| entry.hash == hash);
            let source = entry.and_then(|entry| share.open(entry).ok().map(|file| (entry, file)));
            if let Some((entry, file)) = source {
                write_frame(&mut send, &encode(&Response::File, RESPONSE_LIMIT)?).await?;
                let mut file = tokio::fs::File::from_std(file).take(entry.size);
                let copied = io::copy(&mut file, &mut send).await?;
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
    let _ = timeout(IO_TIMEOUT, conn.closed()).await;
    Ok(())
}

async fn request(
    endpoint: &Endpoint,
    peer: Peer,
    request: Request,
) -> Result<(Connection, RecvStream, Response)> {
    let addr = EndpointAddr::new(peer.id).with_ip_addr(peer.addr);
    let conn = timeout(IO_TIMEOUT, endpoint.connect(addr, PROTOCOL))
        .await
        .with_context(|| format!("connection timed out: {}", peer.addr))??;
    let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
    write_frame(&mut send, &encode(&request, REQUEST_LIMIT)?).await?;
    send.finish()?;
    let response = read_frame(&mut recv, RESPONSE_LIMIT).await?;
    if let Response::Error(message) = response {
        bail!("publisher: {message}");
    }
    Ok((conn, recv, response))
}

pub(crate) async fn fetch_index(identity: SecretKey, peer: Peer) -> Result<Vec<FileEntry>> {
    let endpoint = endpoint(identity, None).await?;
    let result = async {
        let (_conn, _recv, response) = request(&endpoint, peer, Request::Index).await?;
        let Response::Index(entries) = response else {
            bail!("expected a directory index")
        };
        Ok(entries)
    }
    .await;
    endpoint.close().await;
    result
}

pub(crate) async fn fetch_file(
    identity: SecretKey,
    peer: Peer,
    entry: &FileEntry,
    state: &Path,
) -> Result<PathBuf> {
    let cache = state.join("cache");
    fs::create_dir_all(&cache)?;
    let path = cache.join(&entry.hash);
    if let Ok(file) = fs::File::open(&path)
        && file.metadata()?.len() == entry.size
    {
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(file)?;
        if hasher.finalize().to_hex().as_str() == entry.hash {
            return Ok(path);
        }
    }

    let endpoint = endpoint(identity, None).await?;
    let result = async {
        let request_file = Request::File {
            path: entry.path.clone(),
            hash: entry.hash.clone(),
        };
        let (_conn, mut recv, response) = request(&endpoint, peer, request_file).await?;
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
        temporary
            .persist(&path)
            .context("publish verified cache file")?;
        Ok(path)
    }
    .await;
    endpoint.close().await;
    result
}
