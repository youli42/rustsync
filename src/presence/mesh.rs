//! Per-share virtual datagram transport. Only iroh sees application streams.
//! The outer, authenticated subscription carries opaque inner QUIC packets.
use super::*;
use iroh::{
    Endpoint, TransportAddr,
    endpoint::{
        Connection, presets,
        transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit},
    },
};
use iroh_base::CustomAddr;
use std::{
    io,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};

pub(crate) const ALPN: &[u8] = b"rustsync/mesh/1";
const KIND: u64 = 0x5253594e43;
const MAX_HOPS: usize = 8;
const MAX_FRAME: usize = 2048;
const QUEUE: usize = 128;
type Id = [u8; 32];
type Tx = mpsc::Sender<Vec<u8>>;

fn header_size(hops: usize) -> usize {
    1 + 32 * (1 + hops)
}

fn addr(id: &Id) -> CustomAddr {
    CustomAddr::from_parts(KIND, id)
}
#[derive(Debug)]
struct Channel {
    tx: Tx,
    conn: Connection,
    since: std::time::Instant,
    loss: Loss,
    rtt: u16,
}

// Sample deltas instead of lifetime ratios so a recovered link can win again.
// Keep this local: changing the signed report format would partition old peers.
#[derive(Debug, Default)]
struct Loss {
    sent: u64,
    lost: u64,
    penalty: u32,
}

impl Loss {
    fn sample(&mut self, sent: u64, lost: u64) {
        let packets = sent.saturating_sub(self.sent);
        if packets >= 8 {
            let missing = lost.saturating_sub(self.lost).min(packets);
            let sample = missing.saturating_mul(1200) / packets;
            self.penalty = (self.penalty + sample as u32) / 2;
            self.sent = sent;
            self.lost = lost;
        }
    }
}

impl Channel {
    fn cost(&self) -> u32 {
        self.rtt as u32 + self.loss.penalty
    }
}

#[derive(Debug, Default)]
struct Plane {
    links: BTreeMap<EndpointId, BTreeMap<usize, Channel>>,
    routes: BTreeMap<Id, Vec<EndpointId>>,
    inbound: Option<Tx>,
    seen: std::collections::HashSet<blake3::Hash>,
    recent: std::collections::VecDeque<blake3::Hash>,
    forwarded: u64,
}

impl Plane {
    fn direct(&self, next: &EndpointId) -> Option<Tx> {
        self.links
            .get(next)?
            .values()
            .min_by_key(|c| c.cost())
            .map(|c| c.tx.clone())
    }
    // A frame contains the hop count, source, ordered next hops and one
    // opaque QUIC datagram. Pin the path for one packet only: a retransmit
    // can already take a new route. No address supplied here triggers a dial.
    fn dispatch(&mut self, packet: &[u8], local: &Id, previous: &Id) -> Option<(Tx, bool)> {
        let count = usize::from(*packet.first()?);
        if !(1..=MAX_HOPS).contains(&count) {
            return None;
        }
        let header = header_size(count);
        if packet.len() <= header {
            return None;
        }
        let (path, _) = packet[1..header].as_chunks::<32>();
        let at = path.iter().position(|id| id == local)?;
        if at == 0
            || &path[at - 1] != previous
            || path
                .iter()
                .enumerate()
                .any(|(i, id)| path[..i].contains(id))
        {
            return None;
        }
        if path
            .iter()
            .any(|id| id != local && !self.routes.contains_key(id))
        {
            return None;
        }
        let sender = if let Some(next) = path.get(at + 1) {
            // A source route specifies a physical edge. Our own preferred
            // route to the same neighbor may use a different relay.
            (self.direct(&EndpointId::from_bytes(next).ok()?)?, true)
        } else {
            (self.inbound.clone()?, false)
        };
        self.unique(&packet[header..]).then_some(sender)
    }
    fn unique(&mut self, packet: &[u8]) -> bool {
        let key = blake3::hash(packet);
        if !self.seen.insert(key) {
            return false;
        }
        self.recent.push_back(key);
        if self.recent.len() > 8192 {
            self.seen.remove(&self.recent.pop_front().unwrap());
        }
        true
    }
}

type Data = Arc<Mutex<Plane>>;
#[derive(Debug, Clone)]
struct Port {
    local: Id,
    data: Data,
}
#[derive(Debug)]
struct Socket {
    port: Port,
    input: mpsc::Receiver<Vec<u8>>,
    addresses: n0_watcher::Watchable<Vec<CustomAddr>>,
}
impl CustomTransport for Port {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        let (tx, input) = mpsc::channel(QUEUE);
        self.data.lock().unwrap().inbound = Some(tx);
        Ok(Box::new(Socket {
            port: self.clone(),
            input,
            addresses: n0_watcher::Watchable::new(vec![addr(&self.local)]),
        }))
    }
}
impl CustomEndpoint for Socket {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        self.addresses.watch()
    }
    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(self.port.clone())
    }
    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        info: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        let mut n = 0;
        while n < bufs.len() {
            let Poll::Ready(Some(packet)) = self.input.poll_recv(cx) else {
                break;
            };
            let body = &packet[header_size(packet[0] as usize)..];
            if body.len() > bufs[n].len() {
                continue;
            }
            bufs[n][..body.len()].copy_from_slice(body);
            metas[n].len = body.len();
            metas[n].stride = body.len();
            info[n] = RecvInfo::new(
                CustomAddr::from_parts(KIND, &packet[1..33]),
                Some(addr(&self.port.local)),
            );
            n += 1;
        }
        if n > 0 {
            Poll::Ready(Ok(n))
        } else {
            Poll::Pending
        }
    }
}
impl CustomSender for Port {
    fn is_valid_send_addr(&self, dst: &CustomAddr) -> bool {
        dst.id() == KIND && dst.data().len() == 32
    }
    fn poll_send(
        &self,
        _: &mut Context<'_>,
        dst: &CustomAddr,
        _: Option<&CustomAddr>,
        tx: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        let Ok(id) = <&Id>::try_from(dst.data()) else {
            return Poll::Ready(Err(io::ErrorKind::InvalidInput.into()));
        };
        let plane = self.data.lock().unwrap();
        if let Some(path) = plane.routes.get(id)
            && let Some(sender) = path.first().and_then(|next| plane.direct(next))
        {
            let header = header_size(path.len());
            for body in tx
                .contents
                .chunks(tx.segment_size.unwrap_or(tx.contents.len()).max(1))
            {
                if body.len() + header > MAX_FRAME {
                    continue;
                }
                let mut packet = Vec::with_capacity(body.len() + header);
                packet.push(path.len() as u8);
                packet.extend(self.local);
                for hop in path {
                    packet.extend(hop.as_bytes());
                }
                packet.extend(body);
                // As with UDP, signal congestion by loss, never grow an unbounded backlog.
                let _ = sender.try_send(packet);
            }
        }
        Poll::Ready(Ok(()))
    }
}

#[derive(Default)]
pub(super) struct Mesh {
    data: Data,
    endpoint: Option<Endpoint>,
}

impl Mesh {
    fn has_route(&self, id: EndpointId) -> bool {
        self.data.lock().unwrap().routes.contains_key(id.as_bytes())
    }
}

pub(super) type Policy = Arc<Mutex<Budget>>;
pub(super) struct Budget {
    enabled: bool,
    kib: u32,
    next: tokio::time::Instant,
}
impl Default for Budget {
    fn default() -> Self {
        Self {
            enabled: true,
            kib: 0,
            next: tokio::time::Instant::now(),
        }
    }
}
impl Budget {
    fn reserve(&mut self, size: usize) -> Option<tokio::time::Instant> {
        if !self.enabled {
            return None;
        }
        let at = self.next.max(tokio::time::Instant::now());
        if self.kib > 0 {
            self.next = at + Duration::from_secs_f64(size as f64 / (1024. * self.kib as f64));
        }
        Some(at)
    }
}
#[derive(Serialize)]
pub struct NetworkRoute {
    pub share: String,
    pub peer: String,
    pub path: Vec<String>,
    pub latency_ms: u32,
}
#[derive(Default, Serialize)]
pub struct NetworkStatus {
    pub routes: Vec<NetworkRoute>,
    pub forwarded: u64,
}

impl Shared {
    pub(super) fn reachable(&self) -> Vec<EndpointId> {
        self.mesh
            .data
            .lock()
            .unwrap()
            .routes
            .values()
            .filter_map(|v| v.last().copied())
            .collect()
    }
    pub(super) fn stats(&self) -> Stats {
        let mut data = self.mesh.data.lock().unwrap();
        let links = data
            .links
            .iter_mut()
            .filter_map(|(id, channels)| {
                for channel in channels.values_mut() {
                    let stats = channel.conn.stats();
                    channel.loss.sample(stats.sent_packets, stats.lost_packets);
                    channel.rtt = channel
                        .conn
                        .paths()
                        .iter()
                        .find(|p| p.is_selected())
                        .map_or(100, |p| p.rtt().as_millis().clamp(1, 65535) as u16);
                }
                let channel = channels.values().min_by_key(|c| c.cost())?;
                let since = channel.since;
                let paths = channel.conn.paths();
                let selected = paths.iter().find(|p| p.is_selected());
                let ms = channel.rtt;
                let observed = selected.and_then(|p| match p.remote_addr() {
                    TransportAddr::Ip(a) => Some(*a),
                    _ => None,
                });
                Some((
                    *id,
                    Metric {
                        ms,
                        stable: since.elapsed().as_secs() >= 10,
                        observed,
                    },
                ))
            })
            .collect();
        let budget = self.policy.lock().unwrap();
        Stats {
            links,
            relay: budget.enabled,
            kib: budget.kib,
        }
    }
    fn metric(&self, from: EndpointId, to: EndpointId) -> Option<&Metric> {
        self.reports.get(&from)?.mesh.as_ref()?.stats.links.get(&to)
    }
    // Positive edge weights, reciprocal signed adjacency, measured first hop.
    // Charge a small switching cost to keep near-equal paths stable.
    pub(super) fn rebuild(&self) {
        use std::cmp::Reverse;
        let mut plane = self.mesh.data.lock().unwrap();
        let mut queue = std::collections::BinaryHeap::new();
        let mut routes = BTreeMap::new();
        for (&v, channels) in &plane.links {
            let Some(cost) = channels.values().map(Channel::cost).min() else {
                continue;
            };
            let switch = if plane.routes.get(v.as_bytes()).is_some_and(|p| p.len() > 1) {
                12
            } else {
                0
            };
            queue.push(Reverse((cost + switch, v, vec![v])));
        }
        while let Some(Reverse((cost, v, path))) = queue.pop() {
            if routes.contains_key(v.as_bytes()) {
                continue;
            }
            routes.insert(*v.as_bytes(), path.clone());
            let Some(ad) = self.reports.get(&v).and_then(|r| r.mesh.as_ref()) else {
                continue;
            };
            if path.len() >= MAX_HOPS || !ad.stats.relay {
                continue;
            }
            let bandwidth = 16384u32.checked_div(ad.stats.kib).unwrap_or_default();
            for (&next, link) in &ad.stats.links {
                if next == self.ticket.member
                    || routes.contains_key(next.as_bytes())
                    || self.metric(next, v).is_none()
                {
                    continue;
                }
                let mut p = path.clone();
                p.push(next);
                let switch = if plane.routes.get(next.as_bytes()) == Some(&p) {
                    0
                } else {
                    12
                };
                let weight = 40 + link.ms as u32 + bandwidth + if link.stable { 0 } else { 20 };
                queue.push(Reverse((cost + weight + switch, next, p)));
            }
        }
        plane.routes = routes;
    }
    pub(super) fn mesh_neighbors(&self) -> BTreeSet<EndpointId> {
        self.mesh
            .data
            .lock()
            .unwrap()
            .links
            .keys()
            .copied()
            .collect()
    }
}

impl Hub {
    pub fn configure(&self, enabled: bool, kib: u32) {
        *self.policy.lock().unwrap() = Budget {
            enabled,
            kib,
            ..Default::default()
        };
        let mut groups = self.groups.lock().unwrap();
        for group in groups.values_mut() {
            group.publish(now());
        }
        self.update_view(&groups);
    }
    pub fn status(&self) -> NetworkStatus {
        let mut status = NetworkStatus {
            routes: vec![],
            forwarded: 0,
        };
        for (share, s) in self.groups.lock().unwrap().iter() {
            let plane = s.mesh.data.lock().unwrap();
            status.forwarded += plane.forwarded;
            for route in plane.routes.values() {
                let mut prev = s.ticket.member;
                let mut latency_ms = 0;
                for &next in route {
                    latency_ms += s.metric(prev, next).map_or(0, |m| m.ms as u32);
                    prev = next;
                }
                status.routes.push(NetworkRoute {
                    share: share_label(*share),
                    peer: prev.to_string(),
                    path: route.iter().map(ToString::to_string).collect(),
                    latency_ms,
                });
            }
        }
        status
    }

    pub(crate) async fn bind_mesh(&self) -> Result<Vec<(ShareId, Endpoint)>> {
        let pending: Vec<_> = self
            .groups
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, s)| s.mesh.endpoint.is_none() && !s.mesh_neighbors().is_empty())
            .map(|(id, s)| (*id, s.identity.clone(), s.mesh.data.clone()))
            .collect();
        let mut ready = vec![];
        for (id, key, data) in pending {
            let port = Port {
                local: *key.public().as_bytes(),
                data,
            };
            let builder = Endpoint::builder(presets::Minimal)
                .clear_ip_transports()
                .clear_relay_transports()
                .secret_key(key)
                .alpns(vec![ALPN.to_vec()])
                .add_custom_transport(Arc::new(port));
            let ep = crate::network::bind_endpoint(builder).await?;
            self.groups
                .lock()
                .unwrap()
                .get_mut(&id)
                .unwrap()
                .mesh
                .endpoint = Some(ep.clone());
            ready.push((id, ep));
        }
        if !ready.is_empty() {
            self.routes_changed.send_replace(());
        }
        Ok(ready)
    }
    pub(crate) fn unbind_mesh(&self) {
        for s in self.groups.lock().unwrap().values_mut() {
            s.mesh.endpoint = None;
        }
    }
    pub(crate) async fn wait_target(
        &self,
        share: ShareId,
        id: EndpointId,
    ) -> (Endpoint, iroh::EndpointAddr) {
        let mut updates = self.routes_changed.subscribe();
        loop {
            if let Some(target) = self.target(share, id) {
                return target;
            }
            // The sender is owned by this hub.
            updates.changed().await.expect("hub is alive");
        }
    }

    pub(crate) fn has_route(&self, share: ShareId, id: EndpointId) -> bool {
        self.groups
            .lock()
            .unwrap()
            .get(&share)
            .is_some_and(|group| group.mesh.has_route(id))
    }

    pub(crate) fn target(
        &self,
        share: ShareId,
        id: EndpointId,
    ) -> Option<(Endpoint, iroh::EndpointAddr)> {
        let groups = self.groups.lock().unwrap();
        let group = groups.get(&share)?;
        let ep = group.mesh.endpoint.clone()?;
        if !group.mesh.has_route(id) {
            return None;
        }
        Some((
            ep,
            iroh::EndpointAddr::from_parts(id, [TransportAddr::Custom(addr(id.as_bytes()))]),
        ))
    }
}
struct Link(Group, EndpointId, usize);
impl Drop for Link {
    fn drop(&mut self) {
        let mut groups = self.0.hub.groups.lock().unwrap();
        let s = groups.get_mut(&self.0.share).unwrap();
        let mut plane = s.mesh.data.lock().unwrap();
        if let Some(links) = plane.links.get_mut(&self.1) {
            links.remove(&self.2);
            if links.is_empty() {
                plane.links.remove(&self.1);
            }
        }
        drop(plane);
        s.publish(now());
        self.0.hub.update_view(&groups);
    }
}
impl Group {
    pub fn indirect(&self) -> BTreeSet<EndpointId> {
        let groups = self.hub.groups.lock().unwrap();
        let plane = groups[&self.share].mesh.data.lock().unwrap();
        plane
            .routes
            .values()
            .filter(|p| p.len() > 1)
            .filter_map(|p| p.last().copied())
            .collect()
    }
    pub fn candidates(&self) -> BTreeMap<EndpointId, BTreeSet<std::net::SocketAddr>> {
        let groups = self.hub.groups.lock().unwrap();
        let s = &groups[&self.share];
        let mut targets = BTreeMap::new();
        for dest in s.reachable() {
            let addresses: BTreeSet<_> = s
                .reports
                .values()
                .filter(|r| {
                    r.ticket.member == s.ticket.member || s.metric(dest, r.ticket.member).is_some()
                })
                .filter_map(|r| r.mesh.as_ref()?.stats.links.get(&dest)?.observed)
                .filter(|addr| {
                    addr.port() != 0 && !addr.ip().is_unspecified() && !addr.ip().is_multicast()
                })
                .take(8)
                .collect();
            if !addresses.is_empty() {
                targets.insert(dest, addresses);
            }
        }
        targets
    }

    pub(crate) async fn forward(&self, conn: &Connection) -> Result<()> {
        let remote = conn.remote_id();
        let (tx, mut rx) = mpsc::channel(QUEUE);
        let (local, data) = {
            let mut groups = self.hub.groups.lock().unwrap();
            let s = groups.get_mut(&self.share).unwrap();
            {
                let mut plane = s.mesh.data.lock().unwrap();
                ensure!(
                    plane.links.contains_key(&remote) || plane.links.len() < MAX_ROUTES,
                    "mesh link limit"
                );
                let channels = plane.links.entry(remote).or_default();
                ensure!(channels.len() < 4, "too many parallel neighbor connections");
                channels.insert(
                    conn.stable_id(),
                    Channel {
                        tx,
                        conn: conn.clone(),
                        since: std::time::Instant::now(),
                        loss: Loss::default(),
                        rtt: 100,
                    },
                );
            }
            s.publish(now());
            let pair = (*s.ticket.member.as_bytes(), s.mesh.data.clone());
            self.hub.update_view(&groups);
            pair
        };
        let _link = Link(self.clone(), remote, conn.stable_id());
        let write = async {
            let mut out = conn.open_uni().await?;
            while let Some(pkt) = rx.recv().await {
                tokio::time::timeout(Duration::from_secs(10), async {
                    out.write_u16(pkt.len() as u16).await?;
                    out.write_all(&pkt).await?;
                    Ok::<_, anyhow::Error>(())
                })
                .await??;
            }
            Ok::<_, anyhow::Error>(())
        };
        let read = async {
            let mut input = conn.accept_uni().await?;
            loop {
                let size = input.read_u16().await? as usize;
                ensure!((66..=MAX_FRAME).contains(&size), "invalid mesh frame");
                let mut packet = vec![0; size];
                tokio::time::timeout(Duration::from_secs(10), input.read_exact(&mut packet))
                    .await??;
                let Some((sender, transit)) =
                    data.lock()
                        .unwrap()
                        .dispatch(&packet, &local, remote.as_bytes())
                else {
                    continue;
                };
                if transit {
                    let Some(at) = self.hub.policy.lock().unwrap().reserve(size) else {
                        continue;
                    };
                    if at > tokio::time::Instant::now() {
                        tokio::time::sleep_until(at).await;
                    }
                    if !self.hub.policy.lock().unwrap().enabled {
                        continue;
                    }
                }
                if sender.send(packet).await.is_ok() && transit {
                    data.lock().unwrap().forwarded += size as u64;
                }
            }
        };
        tokio::select! { r=write=>r,r=read=>r }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::task::JoinSet;
    #[test]
    fn loss_penalty_recovers_and_ignores_small_samples() {
        let mut loss = Loss::default();
        loss.sample(5, 3);
        assert_eq!(loss.penalty, 0);
        loss.sample(100, 60);
        assert!(loss.penalty > 200);
        for i in 2..=7 {
            loss.sample(i * 100, 60);
        }
        assert!(loss.penalty < 12);
    }

    #[test]
    fn reject_loops_replayed_frames_and_wrong_ingress() {
        let [src, via, dst] = [[1; 32], [2; 32], [3; 32]];
        let mut plane = Plane {
            inbound: Some(mpsc::channel(1).0),
            ..Default::default()
        };
        plane.routes.insert(src, vec![]);
        plane.routes.insert(via, vec![]);
        let packet = [&[2u8][..], &src, &via, &dst, b"opaque"].concat();
        assert!(plane.dispatch(&packet, &dst, &src).is_none());
        let cyclic = [&[3u8][..], &src, &via, &src, &dst, b"loop"].concat();
        assert!(plane.dispatch(&cyclic, &dst, &src).is_none());
        assert!(plane.dispatch(&[8; 66], &dst, &via).is_none());
        assert!(plane.dispatch(&packet, &dst, &via).is_some());
        assert!(plane.dispatch(&packet, &dst, &via).is_none());
    }
    struct Node {
        key: SecretKey,
        group: Group,
        outer: Endpoint,
    }
    impl Node {
        fn id(&self) -> EndpointId {
            self.key.public()
        }
        async fn new(root: &SecretKey, share: ShareId) -> Self {
            let key = SecretKey::generate();
            let group = Hub::default()
                .group(
                    root.public(),
                    key.clone(),
                    Ticket::issue(root, share, key.public()).unwrap(),
                )
                .unwrap();
            let outer = Endpoint::builder(presets::Minimal)
                .secret_key(key.clone())
                .alpns(vec![ALPN.to_vec()])
                .clear_relay_transports()
                .bind()
                .await
                .unwrap();
            Self { key, group, outer }
        }
        async fn link(&self, b: &Self, tasks: &mut JoinSet<()>) {
            let (out, inc) = tokio::join!(self.outer.connect(b.outer.addr(), ALPN), async {
                b.outer.accept().await.unwrap().await
            });
            for (conn, group) in [
                (out.unwrap(), self.group.clone()),
                (inc.unwrap(), b.group.clone()),
            ] {
                tasks.spawn(async move {
                    let _ = group.forward(&conn).await;
                });
            }
        }
    }
    #[tokio::test]
    async fn high_loss_neighbor_can_use_relay_then_recover() {
        let root = SecretKey::generate();
        let share = [2; 32];
        let (a, b, c) = tokio::join!(
            Node::new(&root, share),
            Node::new(&root, share),
            Node::new(&root, share)
        );
        let mut tasks = JoinSet::new();
        a.link(&b, &mut tasks).await;
        b.link(&c, &mut tasks).await;
        a.link(&c, &mut tasks).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            for node in [&a, &b, &c] {
                while node
                    .group
                    .subscribe()
                    .0
                    .first()
                    .is_none_or(|r| r.links().len() != 2)
                {
                    tokio::task::yield_now().await;
                }
            }
        })
        .await
        .unwrap();
        for peer in [&b, &c] {
            for report in peer.group.subscribe().0 {
                a.group.receive(report).unwrap();
            }
        }
        let groups = a.group.hub.groups.lock().unwrap();
        let local = &groups[&share];
        let set_loss = |penalty| {
            {
                let mut plane = local.mesh.data.lock().unwrap();
                for (id, channels) in &mut plane.links {
                    for channel in channels.values_mut() {
                        channel.rtt = 10;
                        channel.loss.penalty = if *id == c.id() { penalty } else { 0 };
                    }
                }
            }
            local.rebuild();
            local.mesh.data.lock().unwrap().routes[c.id().as_bytes()].clone()
        };
        assert_eq!(set_loss(0), vec![c.id()]);
        assert_eq!(set_loss(700), vec![b.id(), c.id()]);
        assert_eq!(set_loss(0), vec![c.id()]);
    }

    #[tokio::test]
    async fn encrypted_three_node_stream() {
        let root = SecretKey::generate();
        let (a, b, c) = tokio::join!(
            Node::new(&root, [1; 32]),
            Node::new(&root, [1; 32]),
            Node::new(&root, [1; 32])
        );
        let mut tasks = JoinSet::new();
        a.link(&b, &mut tasks).await;
        b.link(&c, &mut tasks).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while b
                .group
                .subscribe()
                .0
                .first()
                .is_none_or(|r| r.links().len() != 2)
                || a.group.subscribe().0.is_empty()
                || c.group.subscribe().0.is_empty()
            {
                tokio::task::yield_now().await;
            }
            for node in [&a, &b, &c] {
                node.group.hub.bind_mesh().await.unwrap();
                for peer in [&a, &b, &c] {
                    for report in peer.group.subscribe().0 {
                        node.group.receive(report).unwrap();
                    }
                }
            }
            let (client, addr) = a.group.hub.target([1; 32], c.id()).unwrap();
            let (server, _) = c.group.hub.target([1; 32], a.id()).unwrap();
            assert!(client.bound_sockets().is_empty() && server.bound_sockets().is_empty());
            let (out, inc) = tokio::join!(client.connect(addr, ALPN), async {
                server.accept().await.unwrap().await
            });
            let (out, inc) = (out.unwrap(), inc.unwrap());
            assert_eq!(inc.remote_id(), a.id());
            let mut stream = out.open_uni().await.unwrap();
            stream.write_all(&[37; 32768]).await.unwrap();
            stream.finish().unwrap();
            assert_eq!(
                inc.accept_uni()
                    .await
                    .unwrap()
                    .read_to_end(65536)
                    .await
                    .unwrap(),
                vec![37; 32768]
            );
            assert!(
                b.group.hub.groups.lock().unwrap()[&[1; 32]]
                    .mesh
                    .data
                    .lock()
                    .unwrap()
                    .forwarded
                    > 32768
            );
        })
        .await
        .unwrap();
    }
}
