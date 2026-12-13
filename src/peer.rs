use std::{
    net::SocketAddr,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize, Serializer, ser::SerializeSeq};

use crate::catalog::FileEntry;

pub(crate) type ShareId = [u8; 32];
pub(crate) const MAX_ROUTES: usize = 128;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Ticket {
    pub share: ShareId,
    pub member: EndpointId,
    signature: Signature,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    chain: Vec<(EndpointId, Signature)>,
}

impl Ticket {
    pub fn issue(key: &SecretKey, share: ShareId, member: EndpointId) -> Result<Self> {
        let signature = key.sign(&serde_json::to_vec(&("rustsync/member/1", share, member))?);
        Ok(Self {
            share,
            member,
            signature,
            chain: Vec::new(),
        })
    }

    pub fn delegate(&self, key: &SecretKey, member: EndpointId) -> Result<Self> {
        ensure!(
            key.public() == self.member && self.chain.len() < 16,
            "invalid delegation"
        );
        let mut child = Self::issue(key, self.share, member)?;
        child.chain.clone_from(&self.chain);
        child.chain.push((self.member, self.signature));
        Ok(child)
    }

    pub fn delegated(&self) -> bool {
        !self.chain.is_empty()
    }

    pub fn verify(&self, origin: EndpointId, share: ShareId, member: EndpointId) -> Result<()> {
        ensure!(
            self.share == share && self.member == member,
            "invalid share membership"
        );
        ensure!(self.chain.len() <= 16, "membership chain too long");
        if origin.as_bytes() == &share {
            ensure!(
                self.chain.is_empty() && member != origin,
                "expected an independent device ticket"
            );
        }
        let mut issuer = origin;
        for (next, signature) in &self.chain {
            issuer.verify(
                &serde_json::to_vec(&("rustsync/member/1", share, next))?,
                signature,
            )?;
            issuer = *next;
        }
        issuer.verify(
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
struct SignedName {
    value: String,
    signature: Signature,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Announcement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<SignedName>,
    pub addresses: Addresses,
    pub issued: i64,
    signature: Signature,
}

impl Announcement {
    pub fn new(
        key: &SecretKey,
        origin: EndpointId,
        addresses: Addresses,
        name: Option<&str>,
    ) -> Result<Self> {
        let issued = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
        let signature = key.sign(&serde_json::to_vec(&(
            "rustsync/route/1",
            origin,
            &addresses,
            issued,
        ))?);
        let name = name
            .filter(|name| valid_name(name))
            .map(|value| -> Result<SignedName> {
                Ok(SignedName {
                    value: value.to_owned(),
                    signature: key.sign(&name_payload(origin, issued, value)?),
                })
            })
            .transpose()?;
        Ok(Self {
            name,
            addresses,
            issued,
            signature,
        })
    }

    pub fn name(&self, origin: EndpointId, member: EndpointId) -> Option<String> {
        let profile = self.name.as_ref()?;
        if !valid_name(&profile.value) {
            return None;
        }
        let payload = name_payload(origin, self.issued, &profile.value).ok()?;
        member.verify(&payload, &profile.signature).ok()?;
        Some(profile.value.clone())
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

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 80 && !name.chars().any(char::is_control)
}

fn name_payload(origin: EndpointId, issued: i64, name: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        "rustsync/device-name/1",
        origin,
        issued,
        name,
    ))?)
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

// Keep the content signature readable by peers that predate file timestamps.
pub(crate) fn digest(entries: &[FileEntry]) -> Result<[u8; 32]> {
    #[derive(Serialize)]
    struct SignedEntry<'a> {
        path: &'a str,
        size: u64,
        hash: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        preview_hash: Option<&'a str>,
    }
    hash_sequence(entries.iter().map(|entry| SignedEntry {
        path: &entry.path,
        size: entry.size,
        hash: &entry.hash,
        preview_hash: entry.preview_hash.as_deref(),
    }))
}

pub(crate) fn times_digest(entries: &[FileEntry]) -> Result<[u8; 32]> {
    hash_sequence(entries.iter().map(|entry| &entry.times))
}

fn hash_sequence(items: impl ExactSizeIterator<Item = impl Serialize>) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    let mut serializer = serde_json::Serializer::new(&mut hasher);
    let mut seq = serializer.serialize_seq(Some(items.len()))?;
    for item in items {
        seq.serialize_element(&item)?;
    }
    seq.end()?;
    Ok(*hasher.finalize().as_bytes())
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Stamp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub times_signature: Option<Signature>,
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
            times_signature: None,
            revision,
            digest,
            signature,
        })
    }

    pub fn sign_times(&mut self, key: &SecretKey, share: ShareId, times: [u8; 32]) -> Result<()> {
        self.times_signature = Some(key.sign(&self.times_payload(share, times)?));
        Ok(())
    }

    fn times_payload(&self, share: ShareId, times: [u8; 32]) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "rustsync/file-times/1",
            share,
            self.revision,
            self.digest,
            times,
        ))?)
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
        if let Some(signature) = &self.times_signature {
            origin.verify(
                &self.times_payload(share, times_digest(entries)?)?,
                signature,
            )?;
        } else {
            ensure!(
                entries.iter().all(|entry| entry.times.is_none()),
                "unsigned file timestamps"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Replica {
    #[serde(default)]
    pub block_upload: bool,
    #[serde(default)]
    pub paged_upload: bool,
    pub ticket: Ticket,
    // Only legacy publisher-backed shares have a signed base index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<Stamp>,
}

impl Replica {
    pub fn revision(&self) -> i64 {
        self.stamp.as_ref().map_or(0, |stamp| stamp.revision)
    }

    pub fn legacy_stamp(&self) -> Result<&Stamp> {
        self.stamp
            .as_ref()
            .context("missing signed publisher index")
    }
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
            None,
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
