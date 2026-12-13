use super::*;
use crate::Receiver;

pub(super) fn redeem(
    state: &Path,
    identity: &SecretKey,
    device: EndpointId,
    share: ShareId,
    token: [u8; 32],
) -> Result<Response> {
    let mut catalog = Catalog::open(state)?;
    let (origin, mut replica) = catalog.replica_owner()?.context("no membership")?;
    ensure!(origin.share == Some(share), "not a folder share");
    replica.ticket.verify(origin.id, share, identity.public())?;
    replica.ticket = replica.ticket.delegate(identity, device)?;
    ensure!(
        catalog.authorize_share_code(&share, &token, &device.to_string())?,
        "invalid share code"
    );
    Ok(Response::Delegated(replica))
}

impl Receiver {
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
        let replica = match request(&conn, Request::Redeem { share, token })
            .await
            .context("redeem invitation")?
            .1
        {
            Response::Delegated(replica) => replica,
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
