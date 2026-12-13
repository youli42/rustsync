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
        inviter: Option<Peer>,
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
        let changes = if let Some(inviter) = inviter {
            let client = self.replica_client(repository, replica.clone())?;
            let ep = endpoint(client.identity.clone(), None).await?;
            let conn = client.connect(&ep, inviter, &[]).await?;
            let changes = client
                .read_changes(&conn, Some(crate::changes::View::default().digest()))
                .await;
            ep.close().await;
            changes?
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
        ep.close().await;
        let replica = match response {
            Response::Admitted(bytes) if origin.is_repository() => {
                let key = SecretKey::from_bytes(&bytes);
                ensure!(key.public() == origin.id, "repository key mismatch");
                Catalog::open(&self.state)?.remember_routes(origin.id, share, &[route])?;
                return self.install_repository(origin, key, Some(inviter)).await;
            }
            Response::Delegated(replica) if !origin.is_repository() => replica,
            Response::Error(message) => bail!("{message}"),
            _ => bail!("missing membership"),
        };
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
