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

impl Receiver {
    async fn redeem_at(
        &self,
        ep: &Endpoint,
        hint: &Hint,
        share: ShareId,
        credential: Credential,
    ) -> Result<(Peer, Response, Vec<String>)> {
        let inviter = Peer {
            id: EndpointId::from_bytes(&hint.id)?,
            addr: hint.address,
            share: None,
        };
        let hosts =
            self.with_direct_hosts(hint.alternatives.iter().map(ToString::to_string).collect());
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
        let mut seen = BTreeSet::from([*ep.id().as_bytes()]);
        let mut candidates = discovered
            .iter()
            .map(Hint::from_route)
            .chain(hints)
            .filter(|h| seen.insert(h.id))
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
                    .spawn(async move { receiver.redeem_at(&ep, &route, share, credential).await });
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
            .redeem_at(&ep, &Hint::from_route(&route), share, credential)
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
