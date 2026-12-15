use super::*;
use crate::Receiver;

pub(super) fn redeem(
    state: &Path,
    identity_state: &Path,
    identity: &SecretKey,
    device: EndpointId,
    share: ShareId,
    token: [u8; 32],
) -> Result<Response> {
    let mut catalog = Catalog::open(state)?;
    let (origin, mut replica) = catalog.replica_owner()?.context("no membership")?;
    ensure!(origin.share == Some(share), "not a folder share");
    replica.ticket.verify(origin.id, share, identity.public())?;
    let admission = if origin.is_repository() {
        let key = Catalog::open(identity_state)?.repository_key(origin, None)?;
        Response::Admitted(key.to_bytes())
    } else {
        replica.ticket = replica.ticket.delegate(identity, device)?;
        Response::Delegated(replica)
    };
    ensure!(
        catalog.authorize_share_code(&share, &token, &device.to_string())?,
        "invalid share code"
    );
    Ok(admission)
}

impl Receiver {
    pub(crate) async fn install_repository(
        &self,
        repository: Peer,
        key: SecretKey,
        inviter: Option<(Peer, &Endpoint)>,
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
        let changes = if let Some((inviter, endpoint)) = inviter {
            let client = self.replica_client(repository, replica.clone())?;
            // Redeem is a one-request connection. Keep its UDP endpoint and
            // authenticated path for PeerHello and the required first index.
            let conn = client.connect(endpoint, inviter, &[]).await?;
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
        token: [u8; 32],
    ) -> Result<()> {
        let share = origin.share.context("missing share id")?;
        route.verify(origin.id, share)?;
        // Reopening a joined folder does not require a still-online inviter.
        if Catalog::open(&self.state)?.replica(origin)?.is_some() {
            return Ok(());
        }
        let identity = Catalog::open(&self.identity_state)?.identity()?;
        let addresses = &route.announcement.addresses;
        let inviter = Peer {
            id: route.ticket.member,
            addr: addresses.address,
            share: None,
        };
        let ep = endpoint(identity.clone(), None).await?;
        let conn =
            transport::dial(&ep, inviter, &addresses.alternatives, &self.direct_peers).await?;
        let response = request(&conn, Request::Redeem { share, token })
            .await
            .context("redeem invitation")?
            .1;
        drop(conn);
        let replica = match response {
            Response::Admitted(bytes) if origin.is_repository() => {
                let key = SecretKey::from_bytes(&bytes);
                ensure!(key.public() == origin.id, "repository key mismatch");
                Catalog::open(&self.state)?.remember_routes(origin.id, share, &[route])?;
                let result = self
                    .install_repository(origin, key, Some((inviter, &ep)))
                    .await;
                ep.close().await;
                return result;
            }
            Response::Delegated(replica) if !origin.is_repository() => replica,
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
    let join = receiver.enroll_via_member(origin, route, [1; 32]);
    let (served, joined) = timeout(IO_TIMEOUT, async { tokio::join!(serve, join) }).await?;
    served?;
    assert!(joined.is_err());
    assert!(Catalog::open(tmp.path())?.replica(origin)?.is_none());
    Ok(())
}
