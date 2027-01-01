//! A folder's index lock serializes polls. Never hold a pool lock across network I/O.
use super::*;
use std::{
    hash::{BuildHasher, RandomState},
    time::Instant,
};

pub(crate) fn reconnect_delay(failures: u32) -> Duration {
    let base = 1000u64 << failures.min(5);
    Duration::from_millis(base + RandomState::new().hash_one(failures) % (base / 2))
}

#[derive(Clone, Default)]
pub(crate) struct Pool(Arc<std::sync::Mutex<BTreeMap<ReverseKey, Health>>>);

#[derive(Default)]
struct Health {
    session: Option<Session>,
    failures: u32,
    latency: Duration,
    slow_parts: Option<Instant>,
}

struct Session {
    conn: Connection,
    opened: Instant,
    used: Instant,
}

impl Health {
    fn deadline(&self) -> Duration {
        let estimate = if self.latency.is_zero() {
            Duration::from_secs(5)
        } else {
            self.latency.saturating_mul(4) + Duration::from_secs(1)
        };
        estimate
            .saturating_mul(1 << self.failures.min(2))
            .clamp(Duration::from_secs(3), Duration::from_secs(15))
    }
}

impl Pool {
    pub(super) fn slow_parts(&self, share: ShareId, id: EndpointId) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(&(share, id))
            .and_then(|h| h.slow_parts)
            .is_some_and(|at| at.elapsed() < Duration::from_secs(60))
    }
    pub(super) fn mark_slow_parts(&self, share: ShareId, id: EndpointId) {
        self.0
            .lock()
            .unwrap()
            .entry((share, id))
            .or_default()
            .slow_parts = Some(Instant::now());
    }
    pub(crate) fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
    pub(super) fn timeout(&self, share: ShareId, id: EndpointId) -> Duration {
        self.0
            .lock()
            .unwrap()
            .get(&(share, id))
            .map_or(Duration::from_secs(5), Health::deadline)
    }
    fn take(&self, key: ReverseKey) -> Option<Session> {
        self.0
            .lock()
            .unwrap()
            .get_mut(&key)?
            .session
            .take()
            .filter(|s| {
                s.used.elapsed() < Duration::from_secs(8)
                    && s.opened.elapsed() < Duration::from_secs(45)
                    && s.conn.close_reason().is_none()
            })
    }
}

impl ReplicaClient<'_> {
    async fn poll_index(
        &self,
        ep: &Endpoint,
        peer: Peer,
        hosts: &[String],
        view: &crate::changes::View,
        persistent: bool,
    ) -> Result<(Vec<crate::changes::Change>, bool, Connection)> {
        let key = (self.replica.ticket.share, peer.id);
        let pool = &self.direct_peers.polls;
        let mut cached = persistent.then(|| pool.take(key)).flatten();
        loop {
            let started = Instant::now();
            let reused = cached.is_some();
            let session = match cached.take() {
                Some(session) => session,
                None => Session {
                    conn: self.connect(ep, peer, hosts).await?,
                    opened: Instant::now(),
                    used: Instant::now(),
                },
            };
            let edits = {
                // A half-open QUIC session can outlive the last presence link.
                // If even the request packets remain unacknowledged, retry once
                // on a fresh connection. Keep the longer index budget when the
                // remote is alive but computing a large changeset.
                let rx = session.conn.stats().udp_rx.datagrams;
                let read = self.read_changes(&session.conn, Some(view));
                tokio::pin!(read);
                let result = if reused {
                    match timeout(pool.timeout(key.0, key.1), &mut read).await {
                        Ok(result) => result,
                        Err(_) if session.conn.stats().udp_rx.datagrams == rx => continue,
                        Err(_) => read.await,
                    }
                } else {
                    read.await
                };
                match result {
                    Err(_) if reused && session.conn.close_reason().is_some() => continue,
                    result => result?,
                }
            };
            let latency = started.elapsed();
            let conn = session.conn.clone();
            if persistent && let Some(health) = pool.0.lock().unwrap().get_mut(&key) {
                health.failures = 0;
                if !reused {
                    health.latency = latency;
                }
                health.session = Some(Session {
                    used: Instant::now(),
                    ..session
                });
            }
            return Ok((edits, reused, conn));
        }
    }

    pub async fn repository_changes(
        &self,
        hosts: &[String],
        directory_only: bool,
        merge: impl FnOnce(Vec<crate::changes::Change>) -> Result<Vec<FileEntry>>,
    ) -> Result<crate::PolledIndex> {
        let active = self.group()?.connected();
        let mut targets = self.presence_targets(hosts.to_vec())?;
        let share = self.replica.ticket.share;
        let listener = self.direct_peers.listener.read().unwrap().clone();
        let persistent = listener.is_some();
        if persistent {
            let mut pool = self.direct_peers.polls.0.lock().unwrap();
            pool.retain(|&(scope, id), _| {
                scope == share && targets.iter().any(|(p, _)| p.id == id)
            });
            for (peer, _) in &targets {
                pool.entry((share, peer.id)).or_default();
            }
        }
        if targets.iter().any(|(peer, _)| active.contains(&peer.id)) {
            targets.retain(|(peer, _)| active.contains(&peer.id));
        }
        let mut report = crate::PeerSync {
            attempted: targets.len().min(3),
            ..Default::default()
        };
        if targets.is_empty() {
            return Ok(crate::PolledIndex {
                entries: merge(Vec::new())?,
                peers: report,
                collisions: Vec::new(),
            });
        }
        let offset = (crate::storage::now() / 3000) as usize % targets.len();
        targets.rotate_left(offset);
        let view = Catalog::open(self.state)?.member_view()?;
        let ep = match listener {
            Some(ep) => ep,
            None => endpoint(self.identity.clone(), None).await?,
        };
        let poll = |target: Option<(Peer, Vec<String>)>| {
            let ep = &ep;
            let view = &view;
            async move {
                let (peer, hosts) = target?;
                let result = self.poll_index(ep, peer, &hosts, view, persistent).await;
                Some((peer.id, result))
            }
        };
        let mut targets = targets.into_iter();
        let (a, b, c) = tokio::join!(
            poll(targets.next()),
            poll(targets.next()),
            poll(targets.next())
        );
        let mut sources = Vec::new();
        let mut changes = Vec::new();
        for (id, result) in [a, b, c].into_iter().flatten() {
            match result {
                Ok((batch, reused, conn)) => {
                    sources.push(conn);
                    report.succeeded += 1;
                    report.reused += usize::from(reused);
                    changes.extend(batch);
                }
                Err(error) => {
                    if let Some(health) = self
                        .direct_peers
                        .polls
                        .0
                        .lock()
                        .unwrap()
                        .get_mut(&(share, id))
                    {
                        health.failures = health.failures.saturating_add(1);
                    }
                    eprintln!("Peer index unavailable ({id}): {error:#}");
                }
            }
        }
        // Use the merged, verified index, including paths first seen this poll.
        // Each subsequent source is asked only for details still missing.
        let collisions = view.defer_type_conflicts(&mut changes);
        let entries = merge(changes);
        if !directory_only && let Ok(entries) = &entries {
            for conn in sources {
                image_index::sync(&conn, self.state, entries).await;
            }
        }
        if !persistent {
            ep.close().await;
        }
        Ok(crate::PolledIndex {
            entries: entries?,
            peers: report,
            collisions,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_deadlines_and_jitter() {
        let mut health = Health::default();
        assert_eq!(health.deadline().as_secs(), 5);
        health.latency = Duration::from_millis(20);
        assert_eq!(health.deadline().as_secs(), 3);
        health.failures = 2;
        health.latency = Duration::from_secs(2);
        assert_eq!(health.deadline().as_secs(), 15);
        assert!((32..48).contains(&reconnect_delay(99).as_secs()));
    }
}
