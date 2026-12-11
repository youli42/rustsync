use std::{
    net::SocketAddr,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use crate::catalog::FileEntry;

pub(crate) type ShareId = [u8; 32];
pub(crate) const MAX_ROUTES: usize = 128;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Ticket {
    pub share: ShareId,
    pub member: EndpointId,
    signature: Signature,
}

impl Ticket {
    pub fn issue(key: &SecretKey, share: ShareId, member: EndpointId) -> Result<Self> {
        let signature = key.sign(&serde_json::to_vec(&("rustsync/member/1", share, member))?);
        Ok(Self {
            share,
            member,
            signature,
        })
    }

    pub fn verify(&self, origin: EndpointId, share: ShareId, member: EndpointId) -> Result<()> {
        ensure!(
            self.share == share && self.member == member,
            "invalid share membership"
        );
        origin.verify(
            &serde_json::to_vec(&("rustsync/member/1", share, member))?,
            &self.signature,
        )?;
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Addresses {
    pub address: SocketAddr,
    pub alternatives: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Announcement {
    pub addresses: Addresses,
    pub issued: i64,
    signature: Signature,
}

impl Announcement {
    pub fn new(key: &SecretKey, origin: EndpointId, addresses: Addresses) -> Result<Self> {
        let issued = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
        let signature = key.sign(&serde_json::to_vec(&(
            "rustsync/route/1",
            origin,
            &addresses,
            issued,
        ))?);
        Ok(Self {
            addresses,
            issued,
            signature,
        })
    }

    fn verify(&self, origin: EndpointId, member: EndpointId) -> Result<()> {
        let Addresses {
            address,
            alternatives,
        } = &self.addresses;
        ensure!(
            self.issued >= 0
                && address.port() != 0
                && !address.ip().is_unspecified()
                && !address.ip().is_multicast()
                && alternatives.len() <= 16
                && crate::hosts::normalize(alternatives)? == *alternatives,
            "invalid peer route"
        );
        member.verify(
            &serde_json::to_vec(&("rustsync/route/1", origin, &self.addresses, self.issued))?,
            &self.signature,
        )?;
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Route {
    pub ticket: Ticket,
    pub announcement: Announcement,
}

impl Route {
    pub fn verify(&self, origin: EndpointId, share: ShareId) -> Result<()> {
        self.ticket.verify(origin, share, self.ticket.member)?;
        self.announcement.verify(origin, self.ticket.member)
    }
}

pub(crate) fn digest(entries: &[FileEntry]) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(&mut hasher, entries)?;
    Ok(*hasher.finalize().as_bytes())
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Stamp {
    pub revision: i64,
    pub digest: [u8; 32],
    signature: Signature,
}

impl Stamp {
    pub fn issue(key: &SecretKey, share: ShareId, revision: i64, digest: [u8; 32]) -> Result<Self> {
        let signature = key.sign(&serde_json::to_vec(&(
            "rustsync/index/1",
            share,
            revision,
            digest,
        ))?);
        Ok(Self {
            revision,
            digest,
            signature,
        })
    }

    pub fn verify(&self, origin: EndpointId, share: ShareId, entries: &[FileEntry]) -> Result<()> {
        ensure!(
            self.revision > 0 && digest(entries)? == self.digest,
            "invalid signed index contents"
        );
        origin.verify(
            &serde_json::to_vec(&("rustsync/index/1", share, self.revision, self.digest))?,
            &self.signature,
        )?;
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Replica {
    pub ticket: Ticket,
    pub stamp: Stamp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_bind_members_routes_and_snapshots_to_their_signers() {
        let origin = SecretKey::generate();
        let member = SecretKey::generate();
        let other = SecretKey::generate();
        let share = [1; 32];
        let ticket = Ticket::issue(&origin, share, member.public()).unwrap();
        assert!(
            ticket
                .verify(origin.public(), share, member.public())
                .is_ok()
        );
        assert!(
            ticket
                .verify(origin.public(), [2; 32], member.public())
                .is_err()
        );
        assert!(
            ticket
                .verify(origin.public(), share, other.public())
                .is_err()
        );

        let announcement = Announcement::new(
            &member,
            origin.public(),
            Addresses {
                address: "127.0.0.1:1234".parse().unwrap(),
                alternatives: vec![],
            },
        )
        .unwrap();
        let mut route = Route {
            ticket,
            announcement,
        };
        assert!(route.verify(origin.public(), share).is_ok());
        route.announcement.addresses.address.set_port(4321);
        assert!(route.verify(origin.public(), share).is_err());

        let mut stamp = Stamp::issue(&origin, share, 3, digest(&[]).unwrap()).unwrap();
        assert!(stamp.verify(origin.public(), share, &[]).is_ok());
        stamp.revision = 4;
        assert!(stamp.verify(origin.public(), share, &[]).is_err());
    }
}
