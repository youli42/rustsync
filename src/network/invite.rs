use super::*;
use crate::Receiver;
use crate::share_code::{Credential, Hint, temporary_root};

pub(super) fn redeem(
    state: &Path,
    identity_state: &Path,
    identity: &SecretKey,
    device: EndpointId,
    share: ShareId,
    credential: Credential,
) -> Result<Response> {
    let Credential { token, temporary } = credential;
    let mut catalog = Catalog::open(state)?;
    let (origin, mut replica) = catalog.replica_owner()?.context("no membership")?;
    ensure!(origin.share == Some(share), "not a folder share");
    replica.ticket.verify(origin.id, share, identity.public())?;
    if origin.is_repository() {
        let key = Catalog::open(identity_state)?.repository_key(origin, None)?;
        let expected = match temporary {
            Some(window) => window.token(&temporary_root(&key)),
            None => crate::share_code::permanent_token(&key),
        };
        if expected != blake3::Hash::from_bytes(token) {
            return Err(crate::InvitationRejected.into());
        }
        credential.check()?;
        catalog.admit_member(&share, &device.to_string())?;
        return Ok(Response::Admitted(key.to_bytes()));
    }
    ensure!(temporary.is_none(), "发布共享不接受临时仓库凭证");
    replica.ticket = replica.ticket.delegate(identity, device)?;
    if !catalog.authorize_share_code(&share, &token, &device.to_string())? {
        return Err(crate::InvitationRejected.into());
    }
    Ok(Response::Delegated(replica))
}

// Only on-wire repository hints are size constrained. A signed full route
// from discovery or a publisher can contain DNS names and all 16 addresses.
struct Destination {
    peer: Peer,
    hosts: Vec<String>,
}

impl Destination {
    fn from_route(route: &Route) -> Self {
        let addresses = &route.announcement.addresses;
        Self {
            peer: Peer {
                id: route.ticket.member,
                addr: addresses.address,
                share: None,
            },
            hosts: addresses.alternatives.clone(),
        }
    }

    fn add_hint(targets: &mut Vec<Self>, hint: Hint) -> Result<()> {
        let id = EndpointId::from_bytes(&hint.id)?;
        if let Some(found) = targets.iter_mut().find(|t| t.peer.id == id) {
            if found.peer.addr != hint.address {
                found.hosts.push(hint.address.to_string());
            }
            // Bare IPs inherit the discovered port during resolution. Each
            // alternate in a signed hint belongs to the hint's own port.
            found.hosts.extend(
                hint.alternatives
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, hint.address.port()).to_string()),
            );
        } else {
            targets.push(Self {
                peer: Peer {
                    id,
                    addr: hint.address,
                    share: None,
                },
                hosts: hint.alternatives.iter().map(ToString::to_string).collect(),
            });
        }
        Ok(())
    }
}

impl Receiver {
    async fn redeem_at(
        &self,
        ep: &Endpoint,
        destination: Destination,
        share: ShareId,
        credential: Credential,
    ) -> Result<(Peer, Response, Vec<String>)> {
        let inviter = destination.peer;
        let hosts = self.with_direct_hosts(destination.hosts);
        let conn = transport::dial(ep, inviter, &hosts, &self.direct_peers).await?;
        credential.check()?;
        let response = request(&conn, Request::Redeem { share, credential })
            .await
            .context("redeem invitation")?
            .1;
        Ok((inviter, response, hosts))
    }

    // Race authenticated connections, but install only one verified initial
    // index. A stale address or a member running an older version cannot veto
    // another member's admission.
    pub(crate) async fn join_with_hints(
        &self,
        origin: Peer,
        hints: Vec<Hint>,
        credential: Credential,
    ) -> Result<()> {
        ensure!(origin.is_repository(), "需要仓库共享码");
        if Catalog::open(&self.state)?.replica(origin)?.is_some() {
            return Ok(());
        }
        credential.wait_for_activation().await?;
        let ep = endpoint(Catalog::open(&self.identity_state)?.identity()?, None).await?;
        let result = self.enroll_repository(origin, hints, credential, &ep).await;
        ep.close().await;
        result
    }

    async fn enroll_repository(
        &self,
        origin: Peer,
        hints: Vec<Hint>,
        credential: Credential,
        ep: &Endpoint,
    ) -> Result<()> {
        let share = origin.share.context("missing repository ID")?;
        let discovered = self.discover_members(origin, credential).await;
        credential.check()?;
        let mut targets: Vec<_> = discovered.iter().map(Destination::from_route).collect();
        for hint in hints {
            Destination::add_hint(&mut targets, hint)?;
        }
        let mut candidates = targets
            .into_iter()
            .filter(|t| t.peer.id != ep.id())
            .take(peer::MAX_ROUTES);
        let mut attempts = JoinSet::new();
        let mut failure = None;
        loop {
            while attempts.len() < 8 {
                let Some(route) = candidates.next() else {
                    break;
                };
                let receiver = self.clone();
                let ep = ep.clone();
                attempts
                    .spawn(async move { receiver.redeem_at(&ep, route, share, credential).await });
            }
            let Some(attempt) = attempts.join_next().await else {
                break;
            };
            let (member, bytes, hosts) = match attempt? {
                Ok((member, Response::Admitted(bytes), hosts)) => (member, bytes, hosts),
                Ok((_, Response::Error(message), _))
                    if message == crate::InvitationExpired.to_string() =>
                {
                    failure = Some(crate::InvitationExpired.into());
                    continue;
                }
                Ok(_) => continue,
                Err(error) => {
                    failure.get_or_insert(error);
                    continue;
                }
            };
            let key = SecretKey::from_bytes(&bytes);
            if key.public() != origin.id {
                continue;
            }
            Catalog::open(&self.state)?.remember_routes(origin.id, share, &discovered)?;
            match self
                .install_repository(origin, key, Some((member, ep, &hosts)))
                .await
            {
                Ok(()) => return Ok(()),
                Err(error) => failure = Some(error),
            }
        }
        credential.check()?;
        Err(failure.unwrap_or_else(|| anyhow::anyhow!("请等待支持此共享码的仓库成员上线")))
    }

    pub(crate) async fn install_repository(
        &self,
        repository: Peer,
        key: SecretKey,
        inviter: Option<(Peer, &Endpoint, &[String])>,
    ) -> Result<()> {
        let mut folder = Catalog::open(&self.state)?;
        ensure!(folder.source()?.is_none(), "此目录已有同步关系");
        let device = Catalog::open(&self.identity_state)?;
        device.repository_key(repository, Some(&key))?;
        let member = device.identity()?.public();
        let share = repository.share.context("missing repository ID")?;
        let replica = Replica {
            ticket: Ticket::issue(&key, share, member)?,
            stamp: None,
            block_upload: false,
            paged_upload: false,
        };
        replica.ticket.verify(repository.id, share, member)?;
        // Never report a successful first sync with an empty index just
        // because the inviter disconnected after redeeming the code.
        let changes = if let Some((inviter, endpoint, hosts)) = inviter {
            let client = self.replica_client(repository, replica.clone())?;
            // Redeem is a one-request connection. Keep its UDP endpoint and
            // authenticated path for PeerHello and the required first index.
            let conn = client.connect(endpoint, inviter, hosts).await?;
            client
                .read_changes(&conn, Some(&crate::changes::View::default()))
                .await?
        } else {
            Vec::new()
        };
        folder.save_index(repository, &[], None, Some(&replica), changes, false)?;
        Ok(())
    }

    pub(crate) async fn enroll_via_member(
        &self,
        origin: Peer,
        route: Route,
        credential: Credential,
    ) -> Result<()> {
        let share = origin.share.context("missing share id")?;
        route.verify(origin.id, share)?;
        // Reopening a joined folder does not require a still-online inviter.
        if Catalog::open(&self.state)?.replica(origin)?.is_some() {
            return Ok(());
        }
        credential.check()?;
        let identity = Catalog::open(&self.identity_state)?.identity()?;
        ensure!(!origin.is_repository(), "仓库需要签名邀请");
        let ep = endpoint(identity.clone(), None).await?;
        let (inviter, response, _) = self
            .redeem_at(&ep, Destination::from_route(&route), share, credential)
            .await?;
        let replica = match response {
            Response::Delegated(replica) if !origin.is_repository() => replica,
            Response::Error(message) if message == crate::InvitationRejected.to_string() => {
                return Err(crate::InvitationRejected.into());
            }
            Response::Error(message) => bail!("{message}"),
            _ => bail!("missing membership"),
        };
        ep.close().await;
        replica.ticket.verify(origin.id, share, identity.public())?;
        let mut catalog = Catalog::open(&self.state)?;
        catalog.remember_routes(origin.id, share, &[route])?;
        if catalog.replica(origin)?.is_none() {
            let client = self.replica_client(origin, replica)?;
            let mut index = client.index(inviter).await.context("read inviter index")?;
            catalog.save_index(
                origin,
                &index.entries,
                None,
                index.replica.as_ref(),
                std::mem::take(&mut index.changes),
                true,
            )?;
            index.finish_images(&self.state, true).await;
        }
        Ok(())
    }
}

#[cfg(test)]
#[tokio::test]
async fn member_checks_temporary_mac_and_time_independently() -> Result<()> {
    use crate::share_code::{Temporary, repository};
    let tmp = tempfile::tempdir()?;
    let device = Receiver::open_device(&tmp.path().join("device"))?;
    let _node = device.start_peer("127.0.0.1:0".parse()?).await?;
    let dir = tmp.path().join("folder");
    fs::create_dir(&dir)?;
    let folder = crate::FolderReplica::open(&device, &dir)?;
    folder.create_repository().await?;
    let _active = folder.serve();
    let code = repository(&folder.share_code(ShareCodeKind::Temporary).await?)?;
    let catalog = Catalog::open(&device.identity_state)?;
    let identity = catalog.identity()?;
    let key = catalog.repository_key(code.peer, None)?;
    let joiner = SecretKey::generate().public();
    let admit = |credential| {
        redeem(
            &dir.join(".RustSync"),
            &device.identity_state,
            &identity,
            joiner,
            code.peer.share.unwrap(),
            credential,
        )
    };
    let mut altered = code.credential;
    altered.temporary = None;
    assert!(admit(altered).is_err());
    let mut data = code.credential.temporary.unwrap().bytes();
    data[15] ^= 1;
    altered.temporary = Some(Temporary::from_bytes(data));
    assert!(matches!(admit(altered), Err(e) if e.is::<crate::InvitationRejected>()));
    for timestamp in [0, u64::MAX] {
        data[..8].copy_from_slice(&timestamp.to_be_bytes());
        let window = Temporary::from_bytes(data);
        let token = *window.token(&temporary_root(&key)).as_bytes();
        let error = admit(Credential {
            token,
            temporary: Some(window),
        })
        .err()
        .unwrap();
        assert_eq!(error.is::<crate::InvitationExpired>(), timestamp == 0);
    }
    assert!(matches!(admit(code.credential)?, Response::Admitted(_)));
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn merged_hint_keeps_its_port_for_ipv4_and_ipv6() -> Result<()> {
    let member = SecretKey::generate().public();
    let mut targets = vec![Destination {
        peer: Peer {
            id: member,
            addr: "127.0.0.2:5001".parse()?,
            share: None,
        },
        hosts: vec!["127.0.0.3".into()],
    }];
    Destination::add_hint(
        &mut targets,
        Hint {
            id: *member.as_bytes(),
            address: "127.0.0.4:5002".parse()?,
            alternatives: vec!["127.0.0.5".parse()?, "::1".parse()?],
        },
    )?;
    assert_eq!(targets.len(), 1);
    let dest = &targets[0];
    let resolved = crate::hosts::resolve(&dest.hosts, dest.peer.addr.port()).await;
    assert_eq!(
        resolved,
        [
            "127.0.0.3:5001",
            "127.0.0.4:5002",
            "127.0.0.5:5002",
            "[::1]:5002"
        ]
        .map(|addr| addr.parse::<SocketAddr>().unwrap())
        .into_iter()
        .collect()
    );
    Ok(())
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merged_hint_joins_and_reconnects_without_discovery() -> Result<()> {
    use crate::FolderReplica;
    let tmp = tempfile::tempdir()?;
    let source = tmp.path().join("source");
    let dest = tmp.path().join("dest");
    let state = tmp.path().join("receiver");
    fs::create_dir(&source)?;
    fs::create_dir(&dest)?;
    fs::write(source.join("before"), b"first")?;
    let device = Receiver::open_device(&tmp.path().join("sender"))?;
    let bind = "127.0.0.1:0".parse()?;
    let node = device.start_peer(bind).await?;
    let folder = FolderReplica::open(&device, &source)?;
    let pairing = folder.create_repository().await?;
    let _served = folder.serve();
    let origin =
        crate::share_code::repository(&folder.share_code(ShareCodeKind::Permanent).await?)?.peer;
    let share = origin.share.unwrap();
    let catalog = Catalog::open(&device.identity_state)?;
    let identity = catalog.identity()?;
    let key = catalog.repository_key(origin, None)?;
    let route = |address, alternatives| -> Result<Route> {
        Ok(Route {
            ticket: Ticket::issue(&key, share, identity.public())?,
            announcement: Announcement::new(
                &identity,
                origin.id,
                Addresses {
                    address,
                    alternatives,
                },
                None,
            )?,
        })
    };
    // Discovery reaches a silent UDP port. The signed code's primary IP
    // has no server. Only its alternate IP with the code's port can work.
    let silent = std::net::UdpSocket::bind(bind)?;
    let stale = route(silent.local_addr()?, vec![])?;
    let port = node.peer.addr.port();
    assert_ne!(port, silent.local_addr()?.port());
    let code = crate::share_code::encode_repository(
        &key,
        ShareCodeKind::Permanent,
        SyncMode::Full,
        route(([127, 0, 0, 2], port).into(), vec!["127.0.0.1".into()])?,
        vec![],
    )?;
    {
        let client = Receiver::open_device(&state)?;
        *client.direct_peers.discovery_override.write().unwrap() = Some(vec![stale]);
        let receiver = FolderReplica::open(&client, &dest)?;
        assert_eq!(receiver.join_repository(&code).await?, pairing);
        assert_eq!(receiver.index()?.unwrap().files[0].path, "before");
    }
    fs::write(source.join("after"), b"second")?;
    folder.sync(&pairing, true, false).await?;
    let client = Receiver::open_device(&state)?;
    *client.direct_peers.discovery_override.write().unwrap() = Some(vec![]);
    let receiver = FolderReplica::open(&client, &dest)?;
    assert_eq!(
        receiver.repository_pairing()?.as_deref(),
        Some(pairing.as_str())
    );
    let routes = Catalog::open(&client.in_folder(&dest)?.state)?.routes(share)?;
    assert!(
        routes.iter().any(|r| r.ticket.member == identity.public()
            && r.announcement.addresses.address.port() == port)
    );
    let _registration = receiver.serve();
    receiver.sync(&pairing, true, false).await?;
    assert_eq!(fs::read(dest.join("before"))?, b"first");
    assert_eq!(fs::read(dest.join("after"))?, b"second");
    node.stop().await?;
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn offline_primary_uses_backup_ip_and_full_publisher_route() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let receiver = Receiver::open(tmp.path())?;
    let key = SecretKey::generate();
    let share = *key.public().as_bytes();
    let member = SecretKey::generate();
    let server = endpoint(member.clone(), Some("127.0.0.1:0".parse()?)).await?;
    let client = endpoint(SecretKey::generate(), None).await?;
    let port = server.bound_sockets()[0].port();
    let route = |device: &SecretKey, alternatives: Vec<String>| -> Result<Route> {
        Ok(Route {
            ticket: Ticket::issue(&key, share, device.public())?,
            announcement: Announcement::new(
                device,
                key.public(),
                Addresses {
                    address: SocketAddr::from(([127, 0, 0, 2], port)),
                    alternatives,
                },
                None,
            )?,
        })
    };
    // Only the second member's alternate interface has a listener.
    let code = crate::share_code::encode_repository(
        &key,
        ShareCodeKind::Temporary,
        SyncMode::Full,
        route(&SecretKey::generate(), vec![])?,
        vec![route(&member, vec!["127.0.0.1".into()])?],
    )?;
    let invitation = crate::share_code::repository(&code)?;
    let mut targets = Vec::new();
    Destination::add_hint(&mut targets, invitation.hints[1].clone())?;
    let backup = targets.pop().unwrap();
    assert_eq!(backup.hosts, ["127.0.0.1"]);
    let hosts = vec![
        "127.0.0.3",
        "127.0.0.4",
        "127.0.0.5",
        "127.0.0.1",
        "localhost",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    let full = Destination::from_route(&route(&member, hosts.clone())?);
    assert_eq!(full.hosts, hosts);
    for dest in [backup, full] {
        let serve = async {
            let conn = server.accept().await.context("listener closed")?.await?;
            let (mut send, mut recv) = conn.accept_bi().await?;
            assert!(matches!(
                read_frame::<Request>(&mut recv, REQUEST_LIMIT).await?,
                Request::Redeem { .. }
            ));
            write_frame(
                &mut send,
                &encode(&Response::Admitted(key.to_bytes()), RESPONSE_LIMIT)?,
            )
            .await?;
            send.finish()?;
            let _ = send.stopped().await;
            anyhow::Ok(())
        };
        let dial = receiver.redeem_at(&client, dest, share, invitation.credential);
        let (served, received) = timeout(IO_TIMEOUT, async { tokio::join!(serve, dial) }).await?;
        served?;
        assert!(matches!(received?.1, Response::Admitted(_)));
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn joining_reuses_the_redeeming_socket_and_requires_the_initial_index() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let receiver = Receiver::open(tmp.path())?;
    let key = SecretKey::generate();
    let origin = Peer::repository(key.public());
    let share = origin.share.unwrap();
    let member = SecretKey::generate();
    let server = endpoint(member.clone(), Some("127.0.0.1:0".parse()?)).await?;
    let address = server.bound_sockets()[0];
    let route = Route {
        ticket: Ticket::issue(&key, share, member.public())?,
        announcement: Announcement::new(
            &member,
            origin.id,
            Addresses {
                address,
                alternatives: vec!["127.0.0.2".into()],
            },
            None,
        )?,
    };
    let serve = async {
        let mut source = None;
        for reply in [
            Response::Admitted(key.to_bytes()),
            Response::Members(vec![]),
        ] {
            let incoming = server.accept().await.context("listener closed")?;
            let remote = incoming.remote_addr();
            if let Some(previous) = source.replace(remote.clone()) {
                assert_eq!(remote, previous);
            }
            let conn = incoming.await?;
            let (mut send, mut recv) = conn.accept_bi().await?;
            let request: Request = read_frame(&mut recv, REQUEST_LIMIT).await?;
            match (&reply, request) {
                (Response::Admitted(_), Request::Redeem { .. }) => {}
                (Response::Members(_), Request::PeerHello { ticket, .. }) => {
                    ticket.verify(origin.id, share, conn.remote_id())?;
                }
                _ => bail!("unexpected enrollment request"),
            }
            write_frame(&mut send, &encode(&reply, RESPONSE_LIMIT)?).await?;
            send.finish()?;
            if matches!(reply, Response::Members(_)) {
                let (_, mut recv) = conn.accept_bi().await?;
                assert!(matches!(
                    read_frame(&mut recv, REQUEST_LIMIT).await?,
                    Request::RepositoryChanges(_)
                ));
                // Disconnect before sending the index. Membership alone is insufficient.
                conn.close(0u32.into(), b"no index");
            } else {
                let _ = send.stopped().await;
            }
        }
        anyhow::Ok(())
    };
    let join = receiver.join_with_hints(
        origin,
        vec![Hint::from_route(&route)],
        Credential {
            token: [1; 32],
            temporary: None,
        },
    );
    let (served, joined) = timeout(IO_TIMEOUT, async { tokio::join!(serve, join) }).await?;
    served?;
    assert!(joined.is_err());
    assert!(Catalog::open(tmp.path())?.replica(origin)?.is_none());
    Ok(())
}
