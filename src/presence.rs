use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use crate::peer::{MAX_ROUTES, ShareId, Ticket};

pub(crate) mod mesh;

const LEASE_MS: i64 = 18_000;
const RENEW_MS: i64 = 5_000;
const CLOCK_SKEW_MS: i64 = 10_000;
const MEMBER_LIMIT: usize = MAX_ROUTES + 1;

pub(crate) fn share_label(share: ShareId) -> String {
    blake3::Hash::from_bytes(share).to_hex().to_string()
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct SharedConnection {
    pub share: String,
    pub first: String,
    pub second: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct SharedConnectionEvent {
    pub connection: SharedConnection,
    pub connected: bool,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Report {
    ticket: Ticket,
    version: i64,
    neighbors: BTreeSet<EndpointId>,
    signature: Signature,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mesh: Option<Advertisement>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Advertisement {
    stats: Stats,
    signature: Signature,
}
#[derive(Clone, Serialize, Deserialize)]
struct Stats {
    links: BTreeMap<EndpointId, Metric>,
    relay: bool,
    kib: u32,
}
#[derive(Clone, Serialize, Deserialize)]
struct Metric {
    ms: u16,
    stable: bool,
    observed: Option<std::net::SocketAddr>,
}
fn signed_links(ticket: &Ticket, version: i64, stats: &Stats) -> Vec<u8> {
    serde_json::to_vec(&(
        "rustsync/links/1",
        ticket.share,
        ticket.member,
        version,
        stats,
    ))
    .unwrap()
}
impl Report {
    #[cfg(test)]
    fn links(&self) -> BTreeSet<EndpointId> {
        self.mesh
            .as_ref()
            .map(|m| m.stats.links.keys().copied().collect())
            .unwrap_or_default()
    }
}
fn payload(ticket: &Ticket, version: i64, neighbors: &BTreeSet<EndpointId>) -> Vec<u8> {
    serde_json::to_vec(&(
        "rustsync/presence/1",
        ticket.share,
        ticket.member,
        version,
        neighbors,
    ))
    .expect("presence payload is serializable")
}

impl Report {
    fn verify(&self, origin: EndpointId, share: ShareId) -> Result<()> {
        let member = self.ticket.member;
        self.ticket.verify(origin, share, member)?;
        ensure!(
            self.neighbors.len() <= MEMBER_LIMIT && !self.neighbors.contains(&member),
            "invalid presence neighbors"
        );
        if let Some(m) = &self.mesh {
            ensure!(
                m.stats.links.len() <= MEMBER_LIMIT && !m.stats.links.contains_key(&member),
                "invalid mesh neighbors"
            );
            member.verify(
                &signed_links(&self.ticket, self.version, &m.stats),
                &m.signature,
            )?;
        }
        member.verify(
            &payload(&self.ticket, self.version, &self.neighbors),
            &self.signature,
        )?;
        Ok(())
    }
}

struct Shared {
    origin: EndpointId,
    identity: SecretKey,
    ticket: Ticket,
    mesh: mesh::Mesh,
    policy: mesh::Policy,
    last_version: i64,
    local: BTreeMap<EndpointId, usize>,
    reports: BTreeMap<EndpointId, Report>,
    outgoing: broadcast::Sender<Report>,
}

impl Shared {
    fn publish(&mut self, time: i64) {
        self.last_version = time.max(self.last_version + 1);
        let neighbors = self.local.keys().copied().take(MEMBER_LIMIT).collect();
        let stats = self.stats();
        let report = Report {
            mesh: Some(Advertisement {
                signature: self.identity.sign(&signed_links(
                    &self.ticket,
                    self.last_version,
                    &stats,
                )),
                stats,
            }),
            ticket: self.ticket.clone(),
            version: self.last_version,
            signature: self
                .identity
                .sign(&payload(&self.ticket, self.last_version, &neighbors)),
            neighbors,
        };
        self.reports.insert(self.ticket.member, report.clone());
        let _ = self.outgoing.send(report);
    }
}

#[derive(Clone)]
pub(crate) struct Hub {
    groups: Arc<Mutex<BTreeMap<ShareId, Shared>>>,
    policy: mesh::Policy,
    snapshot: watch::Sender<BTreeSet<SharedConnection>>,
    events: broadcast::Sender<SharedConnectionEvent>,
    routes_changed: watch::Sender<()>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            groups: Arc::default(),
            policy: mesh::Policy::default(),
            snapshot: watch::Sender::default(),
            events: broadcast::channel(256).0,
            routes_changed: watch::Sender::default(),
        }
    }
}

impl Hub {
    pub fn group(&self, origin: EndpointId, identity: SecretKey, ticket: Ticket) -> Result<Group> {
        let share = ticket.share;
        ticket.verify(origin, share, identity.public())?;
        let member = identity.public();
        let mut groups = self.groups.lock().unwrap_or_else(|err| err.into_inner());
        let group = groups.entry(share).or_insert_with(|| Shared {
            origin,
            identity,
            ticket,
            mesh: Default::default(),
            policy: self.policy.clone(),
            last_version: 0,
            local: BTreeMap::new(),
            reports: BTreeMap::new(),
            outgoing: broadcast::channel(256).0,
        });
        ensure!(
            group.origin == origin && group.ticket.member == member,
            "share identity mismatch"
        );
        Ok(Group {
            hub: self.clone(),
            share,
        })
    }

    pub fn events(&self) -> broadcast::Receiver<SharedConnectionEvent> {
        self.events.subscribe()
    }

    pub fn connections(&self) -> watch::Receiver<BTreeSet<SharedConnection>> {
        self.snapshot.subscribe()
    }

    pub fn maintain(&self) {
        let mut groups = self.groups.lock().unwrap_or_else(|err| err.into_inner());
        let time = now();
        let mut changed = false;
        for shared in groups.values_mut() {
            if (!shared.local.is_empty() || !shared.mesh_neighbors().is_empty())
                && shared.last_version <= time - RENEW_MS
            {
                shared.publish(time);
                changed = true;
            }
            let before = shared.reports.len();
            shared
                .reports
                .retain(|_, report| report.version > time - LEASE_MS);
            changed |= shared.reports.len() != before;
        }
        if changed {
            self.update_view(&groups);
        }
    }

    fn update_view(&self, groups: &BTreeMap<ShareId, Shared>) {
        for shared in groups.values() {
            shared.rebuild();
        }
        self.routes_changed.send_replace(());
        let current: BTreeSet<_> = groups
            .iter()
            .flat_map(|(share, shared)| {
                let share = share_label(*share);
                shared.reports.values().flat_map(move |report| {
                    let share = share.clone();
                    // Only our own tracking knows whether our last local link was closed.
                    // The other endpoint's final report can outlive that link by a lease.
                    report
                        .neighbors
                        .iter()
                        .filter(move |&&neighbor| neighbor != shared.ticket.member)
                        .map(move |&neighbor| {
                            let member = report.ticket.member;
                            SharedConnection {
                                share: share.clone(),
                                first: member.min(neighbor).to_string(),
                                second: member.max(neighbor).to_string(),
                            }
                        })
                })
            })
            .collect();
        self.snapshot.send_if_modified(|previous| {
            if *previous == current {
                return false;
            }
            for connection in previous.difference(&current) {
                let _ = self.events.send(SharedConnectionEvent {
                    connection: connection.clone(),
                    connected: false,
                });
            }
            for connection in current.difference(previous) {
                let _ = self.events.send(SharedConnectionEvent {
                    connection: connection.clone(),
                    connected: true,
                });
            }
            *previous = current;
            true
        });
    }
}

#[derive(Clone)]
pub(crate) struct Group {
    hub: Hub,
    share: ShareId,
}

impl Group {
    pub fn connected(&self) -> BTreeSet<EndpointId> {
        let groups = self
            .hub
            .groups
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let s = &groups[&self.share];
        s.local.keys().copied().chain(s.reachable()).collect()
    }

    pub fn track(&self, remote: EndpointId) -> Tracking {
        let mut groups = self
            .hub
            .groups
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let shared = groups.get_mut(&self.share).expect("registered group");
        let count = shared.local.entry(remote).or_default();
        *count += 1;
        if *count == 1 {
            shared.publish(now());
            self.hub.update_view(&groups);
        }
        Tracking {
            group: self.clone(),
            remote,
        }
    }

    pub fn subscribe(&self) -> (Vec<Report>, broadcast::Receiver<Report>) {
        let groups = self
            .hub
            .groups
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let shared = &groups[&self.share];
        let cutoff = now() - LEASE_MS;
        (
            shared
                .reports
                .values()
                .filter(|report| report.version > cutoff)
                .cloned()
                .collect(),
            shared.outgoing.subscribe(),
        )
    }

    pub fn receive(&self, report: Report) -> Result<()> {
        let time = now();
        if report.version <= time - LEASE_MS || report.version > time + CLOCK_SKEW_MS {
            return Ok(());
        }
        let mut groups = self
            .hub
            .groups
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let shared = groups.get_mut(&self.share).expect("registered group");
        let reporter = report.ticket.member;
        if reporter == shared.ticket.member
            || shared
                .reports
                .get(&reporter)
                .is_some_and(|old| old.version >= report.version)
        {
            return Ok(());
        }
        report.verify(shared.origin, self.share)?;
        ensure!(
            shared.reports.contains_key(&reporter) || shared.reports.len() < MEMBER_LIMIT,
            "too many presence reporters"
        );
        shared.reports.insert(reporter, report.clone());
        let _ = shared.outgoing.send(report);
        self.hub.update_view(&groups);
        Ok(())
    }
}

pub(crate) struct Tracking {
    group: Group,
    remote: EndpointId,
}

impl Drop for Tracking {
    fn drop(&mut self) {
        let mut groups = self
            .group
            .hub
            .groups
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let shared = groups.get_mut(&self.group.share).expect("registered group");
        let count = shared
            .local
            .get_mut(&self.remote)
            .expect("tracked connection");
        *count -= 1;
        if *count == 0 {
            shared.local.remove(&self.remote);
            shared.publish(now());
            self.group.hub.update_view(&groups);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_report_cannot_keep_a_closed_local_connection_alive() {
        let a = SecretKey::generate();
        let b = SecretKey::generate();
        let share = [7; 32];
        let hub = Hub::default();
        let local = hub
            .group(
                a.public(),
                a.clone(),
                Ticket::issue(&a, share, a.public()).unwrap(),
            )
            .unwrap();
        let remote = Hub::default()
            .group(
                a.public(),
                b.clone(),
                Ticket::issue(&a, share, b.public()).unwrap(),
            )
            .unwrap();
        let link = local.track(b.public());
        let _remote_link = remote.track(a.public());
        local.receive(remote.subscribe().0.pop().unwrap()).unwrap();
        assert_eq!(hub.connections().borrow().len(), 1);
        drop(link);
        assert!(hub.connections().borrow().is_empty());
        assert!(local.connected().is_empty());
    }

    #[test]
    fn a_relay_preserves_order_and_does_not_cross_share_boundaries() {
        let signer = SecretKey::generate();
        let relay = SecretKey::generate();
        let observer = SecretKey::generate();
        let share = [1; 32];
        let local = Hub::default()
            .group(
                signer.public(),
                signer.clone(),
                Ticket::issue(&signer, share, signer.public()).unwrap(),
            )
            .unwrap();
        let relay_group = Hub::default()
            .group(
                signer.public(),
                relay.clone(),
                Ticket::issue(&signer, share, relay.public()).unwrap(),
            )
            .unwrap();
        let observer_hub = Hub::default();
        let remote = observer_hub
            .group(
                signer.public(),
                observer.clone(),
                Ticket::issue(&signer, share, observer.public()).unwrap(),
            )
            .unwrap();
        let other_share = [2; 32];
        let unrelated = observer_hub
            .group(
                signer.public(),
                observer.clone(),
                Ticket::issue(&signer, other_share, observer.public()).unwrap(),
            )
            .unwrap();
        let mut events = observer_hub.events();

        let connected = local.track(relay.public());
        let first = local.subscribe().0.pop().unwrap();
        assert!(unrelated.receive(first.clone()).is_err());
        relay_group.receive(first.clone()).unwrap();
        remote
            .receive(relay_group.subscribe().0.pop().unwrap())
            .unwrap();
        let event = events.try_recv().unwrap();
        assert!(event.connected);
        assert_eq!(event.connection.share, share_label(share));

        drop(connected);
        relay_group
            .receive(local.subscribe().0.pop().unwrap())
            .unwrap();
        remote
            .receive(relay_group.subscribe().0.pop().unwrap())
            .unwrap();
        let disconnected = events.try_recv().unwrap();
        assert!(!disconnected.connected);
        assert_eq!(disconnected.connection, event.connection);

        remote.receive(first).unwrap();
        assert!(observer_hub.connections().borrow().is_empty());
        assert!(events.try_recv().is_err());
    }
}
