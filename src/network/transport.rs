//! Listener lifecycle, neighbor subscriptions and share-scoped RPC dialing.
//! Only presence dials use the physical transport unconditionally. Normal
//! callers get an authenticated connection to the final device in either case.
use super::*;

const REPORT_LIMIT: usize = 64 * 1024;
const DIAL_HEAD_START: Duration = Duration::from_millis(350);

// On Windows iroh's bind future enumerates network interfaces synchronously.
// Running that poll on the IO driver can starve unrelated heartbeats and RPCs.
#[cfg(windows)]
async fn run_binding<T: Send + 'static>(
    bind: impl Future<Output = T> + Send + 'static,
) -> Result<T> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || runtime.block_on(bind))
        .await
        .context("endpoint binding task failed")
}

pub(crate) async fn bind_endpoint(builder: iroh::endpoint::Builder) -> Result<Endpoint> {
    #[cfg(windows)]
    let result = run_binding(builder.bind()).await?;
    #[cfg(not(windows))]
    let result = builder.bind().await;
    result.context("bind RustSync endpoint")
}

pub(super) async fn endpoint(identity: SecretKey, bind: Option<SocketAddr>) -> Result<Endpoint> {
    let mut builder = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .secret_key(identity);
    if let Some(addr) = bind {
        builder = builder
            .clear_ip_transports()
            .bind_addr(addr)?
            .alpns(vec![PROTOCOL.to_vec()]);
        if addr.ip() == IpAddr::V4(Ipv4Addr::UNSPECIFIED) {
            builder = builder.bind_addr_with_opts(
                SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), addr.port()),
                iroh::endpoint::BindOpts::default().set_is_required(false),
            )?;
        }
    }
    bind_endpoint(builder).await
}

pub(super) async fn start_listener(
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
    {
        let mut slot = direct_peers.listener.write().unwrap();
        ensure!(slot.is_none(), "a peer listener is already running");
        *slot = Some(endpoint.clone());
    }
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
    let mut discovery = JoinSet::new();
    if let Service::Router(router) = &service
        && !router.identity_state.as_os_str().is_empty()
    {
        discovery::listen(&mut discovery, router, &identity, bound);
    }
    *direct_peers.advertised.write().unwrap() = Some(Addresses {
        address: addr,
        alternatives: local_hosts.iter().take(16).cloned().collect(),
    });
    let worker = tokio::spawn(async move {
        accept_requests(endpoint, service, direct_peers, identity, stop).await;
        discovery.shutdown().await;
    });
    Ok(RunningShare {
        peer,
        bound,
        local_hosts,
        shutdown,
        worker,
    })
}

async fn mesh_service(
    ep: Endpoint,
    scope: ShareId,
    service: Arc<Service>,
    peers: DirectPeers,
    key: SecretKey,
) {
    let mut work = JoinSet::new();
    loop {
        tokio::select! {
            _ = work.join_next(), if !work.is_empty() => {}
            incoming = ep.accept() => {
                let Some(incoming) = incoming else { break };
                if work.len() >= 64 {
                    incoming.refuse();
                    continue;
                }
                let (service, peers, key) = (service.clone(), peers.clone(), key.clone());
                work.spawn(async move {
                    let Ok(Ok(conn)) = timeout(IO_TIMEOUT, incoming).await else { return };
                    let result = match service.as_ref() {
                        Service::Origin(origin) if origin.namespace == scope =>
                            handle_origin(conn, origin, &peers, None).await,
                        Service::Router(router) =>
                            handle_routed(conn, router, &peers, &key, Some(scope)).await,
                        _ => return,
                    };
                    if let Err(error) = result {
                        eprintln!("Mesh request ended: {error:#}");
                    }
                });
            }
        }
    }
}

// Publishers do not run subscribe_presence. Probe from the same UDP socket as
// the listener so that both ends of a relayed path can open NAT mappings.
async fn probe_members(service: Arc<Service>, peers: DirectPeers) {
    let mut pending = JoinSet::new();
    let mut active = BTreeSet::new();
    let mut tick = tokio::time::interval(Duration::from_secs(4));
    loop {
        tick.tick().await;
        while let Some(result) = pending.try_join_next() {
            if let Ok(key) = result {
                active.remove(&key);
            }
        }
        let origins = match service.as_ref() {
            Service::Origin(origin) => vec![origin.clone()],
            Service::Router(router) => router.origins.read().unwrap().values().cloned().collect(),
        };
        for origin in origins {
            let indirect = origin.presence.indirect();
            if indirect.is_empty() {
                continue;
            }
            for (id, addrs) in origin.presence.candidates() {
                let key = (origin.namespace, id);
                if !indirect.contains(&id)
                    || active.contains(&key)
                    || active.len() >= peer::MAX_ROUTES
                {
                    continue;
                }
                let Ok(ticket) =
                    Ticket::issue(&origin.identity, origin.namespace, origin.identity.public())
                else {
                    continue;
                };
                let (origin, peers) = (origin.clone(), peers.clone());
                active.insert(key);
                pending.spawn(async move {
                    if origin.access.permits(id, None).await.unwrap_or(false) {
                        let peer = Peer {
                            id,
                            addr: *addrs.first().unwrap(),
                            share: None,
                        };
                        let hosts = addrs.iter().skip(1).map(ToString::to_string).collect();
                        let session = follow_presence(
                            origin.identity.clone(),
                            peer,
                            hosts,
                            ticket,
                            origin.presence.clone(),
                            peers,
                            None,
                        );
                        tokio::select! {_=origin.stopped()=>{},_=session=>{}}
                    }
                    key
                });
            }
        }
    }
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
    let mut mesh = JoinSet::new();
    mesh.spawn(probe_members(service.clone(), direct_peers.clone()));
    let mut cleanup = tokio::time::interval(Duration::from_millis(300));
    let mut binding = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            _ = cleanup.tick(), if binding.is_empty() => {
                direct_peers.presence.maintain();
                #[cfg(test)]
                if direct_peers.defer_mesh.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }
                let presence = direct_peers.presence.clone();
                #[cfg(test)]
                let gate = direct_peers.mesh_bind_gate.clone();
                binding.spawn(async move {
                    #[cfg(test)]
                    if let Some(gate) = gate {
                        let (resume, wait) = oneshot::channel();
                        let _ = gate.send(resume);
                        let _ = wait.await;
                    }
                    presence.bind_mesh().await
                });
            },
            Some(result) = binding.join_next(), if !binding.is_empty() => {
                match result {
                    Ok(Ok(ready)) => for (share, ep) in ready {
                        mesh.spawn(mesh_service(
                            ep, share, service.clone(), direct_peers.clone(), identity.clone(),
                        ));
                    },
                    Ok(Err(err)) => eprintln!("Mesh endpoint: {err:#}"),
                    Err(err) => eprintln!("Mesh binding task: {err}"),
                }
            },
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
                            Service::Origin(origin) => handle_origin(conn, origin, &direct_peers, None).await,
                            Service::Router(router) => handle_routed(conn, router, &direct_peers, &identity,None).await,
                        }
                    }.await;
                    if let Err(error) = result {
                        eprintln!("Request ended: {error:#}");
                    }
                });
            }
        }
    }
    // bind_mesh publishes endpoints into the shared hub. Stop it before
    // clearing that hub or letting another listener reuse it.
    binding.shutdown().await;
    mesh.shutdown().await;
    direct_peers.presence.unbind_mesh();
    direct_peers.listener.write().unwrap().take();
    endpoint.close().await;
    requests.shutdown().await;
}

pub(super) async fn serve_presence(
    mut send: SendStream,
    recv: RecvStream,
    group: &Group,
    direct_peers: &DirectPeers,
    conn: &Connection,
    fast: bool,
    mesh: bool,
) -> Result<()> {
    let _presence = direct_peers.track_presence(group, conn.remote_id());
    let ready = if mesh {
        Response::MeshReady
    } else if fast {
        Response::FastPresenceReady
    } else {
        Response::PresenceReady
    };
    write_frame(&mut send, &encode(&ready, REQUEST_LIMIT)?).await?;
    if mesh {
        tokio::select! { r=group.forward(conn)=>r, r=exchange_presence(send,recv,group,fast,conn)=>r }?;
    } else {
        exchange_presence(send, recv, group, fast, conn).await?;
    }
    Ok(())
}

async fn exchange_presence(
    mut send: SendStream,
    mut recv: RecvStream,
    group: &Group,
    fast: bool,
    conn: &Connection,
) -> Result<()> {
    // Older peers send keepalives once every ten seconds.
    let heartbeat = Duration::from_secs(if fast { 2 } else { 10 });
    let (snapshot, mut changes) = group.subscribe();
    let outgoing = async {
        for report in snapshot {
            write_frame(&mut send, &encode(&report, REPORT_LIMIT)?).await?;
        }
        let mut keepalive = tokio::time::interval(heartbeat);
        loop {
            tokio::select! {
                _ = keepalive.tick() => write_frame(&mut send, b"null").await?,
                report = changes.recv() => match report {
                    Ok(report) => write_frame(&mut send, &encode(&report, REPORT_LIMIT)?).await?,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let (latest, subscription) = group.subscribe();
                        changes = subscription;
                        for report in latest {
                            write_frame(&mut send, &encode(&report, REPORT_LIMIT)?).await?;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                },
            }
        }
    };
    let incoming = async {
        loop {
            // Retain fast disconnect detection on healthy links, particularly
            // for outbound-only replicas whose reverse RPCs depend on this watch.
            let stats = conn.stats();
            let lossy = stats.sent_packets >= 8
                && stats.lost_packets.saturating_mul(20) >= stats.sent_packets;
            let wait = if fast && lossy {
                Duration::from_secs(15)
            } else {
                heartbeat * 3
            };
            let report: Option<Report> = read_frame_within(&mut recv, REPORT_LIMIT, wait).await?;
            if let Some(report) = report {
                group.receive(report)?;
            }
        }
    };
    tokio::select! { result = outgoing => result, result = incoming => result }
}

pub(super) async fn connect(
    endpoint: &Endpoint,
    peer: Peer,
    predefined_hosts: &[String],
    direct_peers: &DirectPeers,
    scope: Option<ShareId>,
) -> Result<(Connection, Option<DirectConnection>)> {
    let conn = routed_dial(endpoint, peer, predefined_hosts, direct_peers, scope).await?;
    let tracked =
        (conn.alpn() != presence::mesh::ALPN).then(|| direct_peers.track(conn.remote_id()));
    Ok((conn, tracked))
}

pub(super) async fn routed_dial(
    endpoint: &Endpoint,
    peer: Peer,
    hosts: &[String],
    peers: &DirectPeers,
    scope: Option<ShareId>,
) -> Result<Connection> {
    let _connection = crate::measure::start("connect");
    let conn = establish(endpoint, peer, hosts, peers, scope).await?;
    drop(crate::measure::start("established"));
    Ok(conn)
}

async fn establish(
    endpoint: &Endpoint,
    peer: Peer,
    hosts: &[String],
    peers: &DirectPeers,
    scope: Option<ShareId>,
) -> Result<Connection> {
    let Some(share) = scope.or(peer.share) else {
        return dial(endpoint, peer, hosts, peers).await;
    };
    // Prefer an established mesh path, but keep the physical fallback alive
    // until an authenticated handshake succeeds on either path.
    let ready = peers.presence.target(share, peer.id).is_some();
    let physical = dial_physical(endpoint, peer, hosts, peers, ready);
    let mesh = async {
        let (mesh, addr) = peers.presence.wait_target(share, peer.id).await;
        let conn = timeout(IO_TIMEOUT, mesh.connect(addr, presence::mesh::ALPN)).await??;
        select_share(conn, peer).await
    };
    // Both handshakes carry large QUIC futures. Keep them off the caller's
    // stack, especially when several repository polls run concurrently.
    let mut mesh = Box::pin(mesh);
    let mut physical = Box::pin(physical);
    tokio::select! {
        biased;
        result = &mut mesh => match result {
            Ok(conn) => Ok(conn),
            Err(_) => physical.await,
        },
        result = &mut physical => match result {
            // The route can arrive before the listener's next bind_mesh tick.
            // Keep the pending dial alive until that endpoint is published.
            Err(_) if peers.presence.has_route(share, peer.id) => timeout(IO_TIMEOUT, mesh).await?,
            other => other,
        }
    }
}

pub(super) async fn dial(
    endpoint: &Endpoint,
    peer: Peer,
    predefined_hosts: &[String],
    peers: &DirectPeers,
) -> Result<Connection> {
    dial_physical(endpoint, peer, predefined_hosts, peers, false).await
}

async fn dial_physical(
    endpoint: &Endpoint,
    peer: Peer,
    predefined_hosts: &[String],
    _peers: &DirectPeers,
    mesh_ready: bool,
) -> Result<Connection> {
    #[cfg(test)]
    ensure!(
        _peers
            .allowed
            .read()
            .unwrap()
            .as_ref()
            .is_none_or(|ids| ids.contains(&peer.id)),
        "blocked physical edge"
    );
    let mut addr = EndpointAddr::new(peer.id).with_ip_addr(peer.addr);
    // With no established path iroh sends the same QUIC Initial over every
    // candidate. A multi-homed peer can receive it over both the LAN and a
    // tunnel. Give the advertised address a head start, but keep fallbacks
    // for stale addresses. Only the authenticated winner receives an RPC.
    // Spend the head start only once. If a mesh route already had it,
    // allow all physical candidates to compete immediately afterwards.
    if mesh_ready {
        tokio::time::sleep(DIAL_HEAD_START).await;
    } else if !predefined_hosts.is_empty()
        && let Ok(Ok(conn)) =
            timeout(DIAL_HEAD_START, endpoint.connect(addr.clone(), PROTOCOL)).await
    {
        return select_share(conn, peer).await;
    }
    for resolved in hosts::resolve(predefined_hosts, peer.addr.port()).await {
        addr = addr.with_ip_addr(resolved);
    }
    let conn = timeout(Duration::from_secs(15), endpoint.connect(addr, PROTOCOL))
        .await
        .context("connection timed out")?
        .with_context(|| format!("connect to {peer}"))?;
    select_share(conn, peer).await
}
async fn select_share(conn: Connection, peer: Peer) -> Result<Connection> {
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
    direct_peers: DirectPeers,
    reverse_state: Option<PathBuf>,
) -> Result<()> {
    let listener = direct_peers.listener.read().unwrap().clone();
    let enabled = listener.is_some();
    let endpoint = match listener {
        Some(ep) => ep,
        None => endpoint(identity, None).await?,
    };
    let result = async {
        let conn = dial(&endpoint, peer, &hosts, &direct_peers).await?;
        let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
        let share = ticket.share;
        let request = Request::WatchPresence {
            ticket,
            fast_heartbeat: true,
            mesh: enabled,
            reverse: reverse_state.is_some(),
        };
        write_frame(&mut send, &encode(&request, REQUEST_LIMIT)?).await?;
        let (fast, mesh) = match read_frame::<Response>(&mut recv, REQUEST_LIMIT).await? {
            Response::MeshReady => (true, true),
            Response::FastPresenceReady => (true, false),
            Response::PresenceReady => (false, false),
            _ => bail!("peer did not accept presence subscription"),
        };
        let _presence = direct_peers.track_presence(&group, peer.id);
        let exchange = async {
            tokio::select! {
                r = exchange_presence(send, recv, &group, fast, &conn) => r,
                r = group.forward(&conn), if mesh => r,
            }
        };
        if let Some(state) = &reverse_state {
            tokio::select! {
                result = exchange => result,
                result = accept_reverse_requests(&conn, state, share, &direct_peers) => result,
            }
        } else {
            exchange.await
        }
    }
    .await;
    if !enabled {
        endpoint.close().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn listener_stop_cancels_pending_mesh_bind_before_restart() -> Result<()> {
        let (gate, mut started) = tokio::sync::mpsc::unbounded_channel();
        let peers = DirectPeers {
            mesh_bind_gate: Some(gate),
            ..Default::default()
        };
        let identity = SecretKey::generate();
        for _ in 0..2 {
            let listener = start_replica(
                identity.clone(),
                "127.0.0.1:0".parse()?,
                Router::default(),
                peers.clone(),
            )
            .await?;
            let resume = timeout(Duration::from_secs(5), started.recv())
                .await?
                .unwrap();
            assert!(!resume.is_closed());
            timeout(Duration::from_secs(5), listener.stop()).await??;
            assert!(resume.is_closed(), "bind task outlived its listener");
        }
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "current_thread")]
    async fn slow_binding_allows_other_network_tasks_to_make_progress() -> Result<()> {
        // Model a synchronous Windows adapter query. Only the runtime thread
        // can send the reply, and only after the query has started.
        let (started, ready) = oneshot::channel();
        let (reply, received) = std::sync::mpsc::channel();
        let responder = tokio::spawn(async move {
            ready.await.unwrap();
            reply.send(()).unwrap();
        });
        run_binding(async move {
            started.send(()).unwrap();
            received.recv_timeout(Duration::from_secs(3))
        })
        .await??;
        responder.await?;
        Ok(())
    }
}
