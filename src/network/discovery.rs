//! Discovery is only a source of signed routes. A joining client must still
//! authenticate the QUIC peer, redeem its code and verify the first index.
use super::*;
use crate::share_code::{Credential, Temporary, temporary_root};
use ring::{
    aead::{self, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use tokio::net::{TcpListener, TcpStream, UdpSocket};

const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 82, 83);
const PORT: u16 = 48224;
const MAGIC: &[u8; 8] = b"RS3-LAN1";
const TEMP_MAGIC: &[u8; 8] = b"RS3-TMP1";
const SIZE: usize = 1200;
const WINDOW: Duration = Duration::from_millis(650);
type Query = [u8; 64];

// Lifetime is exactly that of the inbound folder registration. Never open
// databases or read keys in response to an unauthenticated network packet.
#[derive(Default)]
pub(crate) struct Registration {
    pub(super) active: watch::Sender<()>,
    pub(super) verified: super::VerifiedCopies,
    discovery: Option<DiscoveryKeys>,
}

struct DiscoveryKeys {
    ticket: Ticket,
    permanent: [u8; 32],
    temporary_root: [u8; 32],
}

impl Registration {
    pub(crate) fn new(state: &Path, device: &Path) -> Self {
        let credentials = || -> Result<_> {
            let (peer, replica) = Catalog::open(state)?
                .replica_owner()?
                .context("no membership")?;
            ensure!(peer.is_repository(), "not a repository");
            let key = Catalog::open(device)?.repository_key(peer, None)?;
            Ok(DiscoveryKeys {
                ticket: replica.ticket,
                permanent: *crate::share_code::permanent_token(&key).as_bytes(),
                temporary_root: temporary_root(&key),
            })
        };
        Self {
            discovery: credentials().ok(),
            ..Default::default()
        }
    }
}

fn query(credential: &Credential) -> Result<Query> {
    let mut data = [0; 64];
    if let Some(window) = credential.temporary {
        data[..8].copy_from_slice(TEMP_MAGIC);
        data[8..24].copy_from_slice(&window.bytes());
        SystemRandom::new().fill(&mut data[24..32])?;
    } else {
        data[..8].copy_from_slice(MAGIC);
        SystemRandom::new().fill(&mut data[8..32])?;
    }
    let tag = blake3::keyed_hash(&credential.token, &data[..32]);
    data[32..].copy_from_slice(tag.as_bytes());
    Ok(data)
}

fn cipher(token: &[u8; 32]) -> Result<LessSafeKey> {
    let key = blake3::derive_key("RustSync RS3 discovery response v1", token);
    Ok(LessSafeKey::new(UnboundKey::new(&aead::AES_256_GCM, &key)?))
}

fn answer(
    router: &Router,
    identity: &SecretKey,
    query: &Query,
    local_addr: impl FnOnce() -> io::Result<SocketAddr>,
) -> Result<Vec<u8>> {
    let temporary = if query.starts_with(TEMP_MAGIC) {
        let window = Temporary::from_bytes(query[8..24].try_into().unwrap());
        window.check()?;
        Some(window)
    } else {
        ensure!(query.starts_with(MAGIC), "unknown query");
        None
    };
    let (ticket, token) = router
        .replicas
        .read()
        .unwrap()
        .values()
        .filter_map(|r| r.discovery.as_ref())
        .find_map(|keys| {
            let token = match temporary {
                Some(window) => *window.token(&keys.temporary_root).as_bytes(),
                None => keys.permanent,
            };
            (keys.ticket.member == identity.public()
                && blake3::keyed_hash(&token, &query[..32]) == query[32..])
                .then(|| (keys.ticket.clone(), token))
        })
        .context("no matching repository")?;
    let origin = EndpointId::from_bytes(&ticket.share)?;
    let announcement = Announcement::new(
        identity,
        origin,
        Addresses {
            address: local_addr()?,
            alternatives: Vec::new(),
        },
        None,
    )?;
    let mut body = serde_json::to_vec(&Route {
        ticket,
        announcement,
    })?;
    let mut nonce = [0; 12];
    SystemRandom::new().fill(&mut nonce)?;
    cipher(&token)?.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(query),
        &mut body,
    )?;
    let mut response = nonce.to_vec();
    response.extend(body);
    ensure!(response.len() <= SIZE, "oversize route");
    Ok(response)
}

fn verify(origin: Peer, token: &[u8; 32], query: &Query, packet: &mut [u8]) -> Result<Route> {
    ensure!((28..=SIZE).contains(&packet.len()), "invalid route length");
    let (nonce, body) = packet.split_at_mut(12);
    let plain = cipher(token)?.open_in_place(
        Nonce::try_assume_unique_for_key(nonce)?,
        Aad::from(query),
        body,
    )?;
    let route: Route = serde_json::from_slice(plain)?;
    route.verify(origin.id, origin.share.context("missing share")?)?;
    Ok(route)
}

fn interfaces(bind: Ipv4Addr) -> BTreeSet<Ipv4Addr> {
    if !bind.is_unspecified() {
        return BTreeSet::from([bind]);
    }
    netdev::get_interfaces()
        .into_iter()
        .filter(|nic| nic.is_up())
        .flat_map(|nic| nic.ipv4.into_iter().map(|ip| ip.addr()))
        .chain([Ipv4Addr::LOCALHOST])
        .collect()
}

fn multicast_listener() -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

async fn serve_lan(
    socket: UdpSocket,
    router: Router,
    identity: SecretKey,
    bind: Ipv4Addr,
    port: u16,
) {
    let mut refresh = tokio::time::interval(Duration::from_secs(30));
    let mut joined = BTreeSet::new();
    // Receive even oversized datagrams without a WSAEMSGSIZE error on Windows.
    let mut buf = vec![0; 65536];
    loop {
        tokio::select! {
            _ = refresh.tick() => {
                let Ok(current) = tokio::task::spawn_blocking(move || interfaces(bind)).await else { continue };
                for ip in joined.difference(&current) {
                    let _ = socket.leave_multicast_v4(GROUP, *ip);
                }
                joined.retain(|ip| current.contains(ip));
                for ip in current {
                    if !joined.contains(&ip) && socket.join_multicast_v4(GROUP, ip).is_ok() {
                        joined.insert(ip);
                    }
                }
            }
            packet = socket.recv_from(&mut buf) => {
                let Ok((len, from)) = packet else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                // The padded request bounds the reply size even on replay.
                if len != SIZE || !(buf.starts_with(MAGIC) || buf.starts_with(TEMP_MAGIC)) || bind.is_loopback() != from.ip().is_loopback() && !bind.is_unspecified() {
                    continue;
                }
                let query = buf[..64].try_into().unwrap();
                // Only look up the outgoing interface after verifying the proof.
                let local_addr = || {
                    let local = std::net::UdpSocket::bind((bind, 0))?;
                    local.connect(from)?;
                    Ok(SocketAddr::new(local.local_addr()?.ip(), port))
                };
                if let Ok(data) = answer(&router, &identity, query, local_addr) {
                    let _ = socket.send_to(&data, from).await;
                }
            }
        }
    }
}

async fn serve_direct(mut stream: TcpStream, router: Router, identity: SecretKey) -> Result<()> {
    let mut query = [0; 64];
    stream.read_exact(&mut query).await?;
    let data = answer(&router, &identity, &query, || stream.local_addr())?;
    stream.write_all(&data).await?;
    Ok(())
}

pub(super) fn listen(
    tasks: &mut JoinSet<()>,
    router: &Router,
    identity: &SecretKey,
    bound: SocketAddr,
) {
    if let IpAddr::V4(bind) = bound.ip() {
        match multicast_listener() {
            Ok(socket) => {
                tasks.spawn(serve_lan(
                    socket,
                    router.clone(),
                    identity.clone(),
                    bind,
                    bound.port(),
                ));
            }
            Err(error) => eprintln!("LAN discovery unavailable: {error}"),
        }
    }
    // A configured IP:port can bootstrap an unknown QUIC identity, even on
    // networks that block multicast. TCP uses the same number as sync UDP.
    let (router, identity) = (router.clone(), identity.clone());
    tasks.spawn(async move {
        let listener = match TcpListener::bind(bound).await {
            Ok(listener) => listener,
            Err(error) => { eprintln!("Direct discovery unavailable: {error}"); return; }
        };
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                _ = clients.join_next(), if !clients.is_empty() => {}
                accepted = listener.accept(), if clients.len() < 16 => {
                    let Ok((stream, _)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    clients.spawn(timeout(Duration::from_secs(2), serve_direct(stream, router.clone(), identity.clone())));
                }
            }
        }
    });
}

async fn multicast(
    ip: Ipv4Addr,
    query: Query,
    origin: Peer,
    token: [u8; 32],
) -> io::Result<Vec<Route>> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.bind(&SocketAddr::from((ip, 0)).into())?;
    socket.set_multicast_if_v4(&ip)?;
    socket.set_multicast_ttl_v4(1)?;
    socket.set_nonblocking(true)?;
    let socket = UdpSocket::from_std(socket.into())?;
    let mut packet = [0; SIZE];
    packet[..64].copy_from_slice(&query);
    let mut buf = [0; SIZE + 1];
    let mut found = BTreeMap::new();
    let mut send = tokio::time::interval(Duration::from_millis(250));
    let until = tokio::time::sleep(WINDOW);
    tokio::pin!(until);
    loop {
        tokio::select! {
            _ = &mut until => break,
            _ = send.tick() => { socket.send_to(&packet, (GROUP, PORT)).await?; }
            packet = socket.recv_from(&mut buf) => {
                let (len, from) = packet?;
                if let Ok(route) = verify(origin, &token, &query, &mut buf[..len])
                    && route.announcement.addresses.address.ip() == from.ip() {
                    found.insert(route.ticket.member, route);
                    if found.len() >= peer::MAX_ROUTES { break; }
                }
            }
        }
    }
    Ok(found.into_values().collect())
}

async fn direct(host: SocketAddr, query: Query, origin: Peer, token: [u8; 32]) -> Result<Route> {
    let mut stream = TcpStream::connect(host).await?;
    stream.write_all(&query).await?;
    let mut bytes = Vec::new();
    stream.take(SIZE as u64 + 1).read_to_end(&mut bytes).await?;
    verify(origin, &token, &query, &mut bytes)
}

async fn find(
    origin: Peer,
    credential: Credential,
    bind: IpAddr,
    hosts: Vec<String>,
) -> Vec<Route> {
    let token = credential.token;
    let mut searches = JoinSet::new();
    for host in hosts
        .iter()
        .filter_map(|h| h.parse().ok())
        .take(peer::MAX_ROUTES)
    {
        let Ok(query) = query(&credential) else {
            continue;
        };
        searches.spawn(async move {
            match timeout(WINDOW, direct(host, query, origin, token)).await {
                Ok(Ok(route)) => vec![route],
                _ => vec![],
            }
        });
    }
    if let IpAddr::V4(ip) = bind
        && let Ok(interfaces) = tokio::task::spawn_blocking(move || interfaces(ip)).await
    {
        for ip in interfaces {
            let Ok(query) = query(&credential) else {
                continue;
            };
            searches.spawn(async move {
                multicast(ip, query, origin, token)
                    .await
                    .unwrap_or_default()
            });
        }
    }
    let mut found = BTreeMap::new();
    while let Some(result) = searches.join_next().await {
        for route in result.unwrap_or_default() {
            found.insert(route.ticket.member, route);
        }
    }
    found.into_values().take(peer::MAX_ROUTES).collect()
}

impl crate::Receiver {
    pub(super) async fn discover_members(
        &self,
        origin: Peer,
        credential: Credential,
    ) -> Vec<Route> {
        #[cfg(test)]
        if let Some(routes) = self.direct_peers.discovery_override.read().unwrap().clone() {
            return routes;
        }
        let bind = self
            .direct_peers
            .listener
            .read()
            .unwrap()
            .as_ref()
            .and_then(|ep| ep.bound_sockets().into_iter().next())
            .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |addr| addr.ip());
        find(origin, credential, bind, self.with_direct_hosts(vec![])).await
    }

    // A returning member can have missed every announcement from newer
    // members. Bootstrap normal PeerHello exchange without redeeming a code.
    pub(crate) async fn rediscover_members(&self, origin: Peer) -> Result<()> {
        let credentials = self
            .router
            .replicas
            .read()
            .unwrap()
            .get(&self.state)
            .and_then(|r| r.discovery.as_ref())
            .map(|keys| (keys.ticket.member, keys.ticket.share, keys.permanent));
        let Some((local, share, token)) = credentials else {
            return Ok(());
        };
        let mut routes = self
            .discover_members(
                origin,
                Credential {
                    token,
                    temporary: None,
                },
            )
            .await;
        routes.retain(|r| r.ticket.member != local);
        if !routes.is_empty() {
            Catalog::open(&self.state)?.remember_routes(origin.id, share, &routes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_discovery_requires_an_active_matching_repository() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let device = crate::Receiver::open_device(&tmp.path().join("device"))?;
        let node = device.start_peer("127.0.0.1:0".parse()?).await?;
        let dir = tmp.path().join("folder");
        fs::create_dir(&dir)?;
        let folder = crate::FolderReplica::open(&device, &dir)?;
        let peer: Peer = folder.create_repository().await?.parse()?;
        let active = folder.serve();
        let code =
            crate::share_code::repository(&folder.share_code(ShareCodeKind::Permanent).await?)?;
        let temporary =
            crate::share_code::repository(&folder.share_code(ShareCodeKind::Temporary).await?)?;
        // No multicast interface: only the configured host can supply an ID.
        let lookup = |token| {
            find(
                peer,
                token,
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                vec![node.bound().to_string()],
            )
        };
        let routes = lookup(code.credential).await;
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].announcement.addresses.address, node.bound());
        assert_eq!(routes[0].ticket.member.to_string(), device.device_id()?);
        assert_eq!(lookup(temporary.credential).await.len(), 1);
        let mut forged = temporary.credential;
        forged.token[0] ^= 1;
        assert!(lookup(forged).await.is_empty());
        assert!(
            lookup(Credential {
                token: temporary.credential.token,
                temporary: None
            })
            .await
            .is_empty()
        );
        let identity = Catalog::open(&device.identity_state)?.identity()?;
        let challenge = query(&code.credential)?;
        let mut packet = answer(&device.router, &identity, &challenge, || Ok(node.bound()))?;
        assert!(
            verify(
                peer,
                &code.credential.token,
                &query(&code.credential)?,
                &mut packet.clone()
            )
            .is_err()
        );
        packet[15] ^= 1;
        assert!(verify(peer, &code.credential.token, &challenge, &mut packet).is_err());
        drop(active);
        assert!(lookup(code.credential).await.is_empty());
        assert!(lookup(temporary.credential).await.is_empty());
        Ok(())
    }
}
