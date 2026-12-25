//! Exchange a bounded manifest, then one byte per chunk specifying which
//! chunks to send. No peer can request bytes outside the selected file.
pub(crate) mod batch;
use super::*;
use rusqlite::{OptionalExtension, params};
use tokio::io::{AsyncSeekExt, SeekFrom};

const MIN: usize = 16 * 1024;
const MAX: usize = 256 * 1024;
pub(super) const SINGLE_FRAME_MAX: u64 = 1 << 30;
const MAX_FILE: u64 = 16 * SINGLE_FRAME_MAX;
const PAGE: usize = 2048;
const PAGE_BYTES: usize = PAGE * 128;
pub(crate) fn supported(entry: &FileEntry) -> bool {
    (delta::MIN_FILE_SIZE..=MAX_FILE).contains(&entry.size)
}

#[derive(Serialize, Deserialize, PartialEq, Clone)]
pub(crate) struct Part {
    pub(crate) hash: String,
    pub(crate) len: usize,
}
pub(crate) type Plan = Vec<Part>;

#[cfg(test)]
#[test]
fn validate_page_boundaries_and_single_frame_compatibility() {
    let part = Part {
        hash: blake3::hash(b"sample").to_hex().to_string(),
        len: MAX,
    };
    let page = vec![part; PAGE];
    let size = SINGLE_FRAME_MAX + 1;
    assert!(page_end(&page[..8], 0, size).is_err());
    assert!(page_end(&page, 0, SINGLE_FRAME_MAX).is_err());
    assert!(page_end(&[], 0, size).is_err());
    let first = page_end(&page, 0, size).unwrap();
    assert_eq!(page_end(&page, first, size).unwrap(), SINGLE_FRAME_MAX);
    assert!(page_end(&page, SINGLE_FRAME_MAX, size).is_err());
    let tail = Part {
        hash: page[0].hash.clone(),
        len: 1,
    };
    assert_eq!(page_end(&[tail], SINGLE_FRAME_MAX, size).unwrap(), size);
    assert_eq!(
        page_end(&[page.clone(), page].concat(), 0, SINGLE_FRAME_MAX).unwrap(),
        SINGLE_FRAME_MAX
    );
}

fn page_end(page: &[Part], mut total: u64, size: u64) -> Result<u64> {
    let paged = size > SINGLE_FRAME_MAX;
    let limit = if paged {
        PAGE
    } else {
        (SINGLE_FRAME_MAX / MIN as u64) as usize
    };
    ensure!(
        !page.is_empty() && page.len() <= limit,
        "invalid manifest page"
    );
    for p in page {
        crate::catalog::validate_hash(&p.hash)?;
        ensure!((1..=MAX).contains(&p.len), "invalid block size");
        total += p.len as u64;
        ensure!(
            total <= size && (p.len >= MIN || total == size),
            "invalid block boundary"
        );
    }
    ensure!(
        total == size || (paged && page.len() == PAGE),
        "incomplete manifest page"
    );
    Ok(total)
}

// Only sizes which used to fall back to whole-file transfer use multiple
// frames. The signed file size bounds the total number of pages and parts.
async fn read_plan(recv: &mut RecvStream, size: u64) -> Result<Plan> {
    ensure!(size > 0 && size <= MAX_FILE, "invalid manifest size");
    let mut plan = Vec::new();
    let mut total = 0;
    let limit = if size > SINGLE_FRAME_MAX {
        PAGE_BYTES
    } else {
        RESPONSE_LIMIT
    };
    while total < size {
        let page: Plan = read_frame_within(recv, limit, INDEX_TIMEOUT).await?;
        total = page_end(&page, total, size)?;
        plan.extend(page);
    }
    Ok(plan)
}

pub(super) async fn send_parts(
    file: fs::File,
    entry: &FileEntry,
    send: &mut SendStream,
    recv: &mut RecvStream,
    transfer: &Transfer,
    adaptive: bool,
) -> Result<()> {
    let size = entry.size;
    let (pages, mut reader) = tokio::sync::mpsc::channel(1);
    let expected = entry.hash.clone();
    let worker = tokio::task::spawn_blocking(move || -> Result<_> {
        use std::io::Read;
        let mut source = file;
        let mut plan = Vec::new();
        let mut lengths = Vec::new();
        let mut digest = blake3::Hasher::new();
        for part in crate::chunking::stream((&mut source).take(size), size, !adaptive) {
            let part = part?;
            if size > SINGLE_FRAME_MAX && plan.len() == PAGE {
                pages
                    .blocking_send(encode(&plan, PAGE_BYTES)?)
                    .map_err(|_| anyhow::anyhow!("manifest cancelled"))?;
                plan.clear();
            }
            digest.update(&part.data);
            lengths.push(part.data.len());
            plan.push(Part {
                hash: blake3::hash(&part.data).to_hex().to_string(),
                len: part.data.len(),
            });
        }
        ensure!(
            digest.finalize().to_hex().as_str() == expected,
            "source changed"
        );
        Ok((lengths, encode(&plan, RESPONSE_LIMIT)?, source))
    });
    while let Some(page) = reader.recv().await {
        write_frame(send, &page).await?;
    }
    let (lengths, last, file) = worker.await??;
    write_frame(send, &last).await?;
    let mask = read_payload_within(recv, lengths.len(), INDEX_TIMEOUT).await?;
    ensure!(
        mask.len() == lengths.len() && mask.iter().all(|&bit| bit <= 1),
        "invalid block mask"
    );
    let mut file = tokio::fs::File::from_std(file);
    let mut offset = 0;
    let mut data = vec![0; MAX];
    for (len, wanted) in lengths.into_iter().zip(mask) {
        if wanted == 1 {
            file.seek(SeekFrom::Start(offset)).await?;
            file.read_exact(&mut data[..len]).await?;
            write_frame(send, &data[..len]).await?;
            transfer.progress(len, len);
        } else {
            transfer.progress(len, 0);
        }
        offset += len as u64;
    }
    Ok(())
}

fn lookup(
    db: &rusqlite::Connection,
    target: &str,
    p: &Part,
    upload: bool,
) -> Result<Option<Vec<u8>>> {
    // Incoming uploads may reuse only blocks of live files, never private history.
    let sql = "SELECT size FROM incoming WHERE target=?1 AND hash=?2
        UNION ALL SELECT size FROM blocks WHERE hash=?2 AND (?3=0 OR EXISTS(
        SELECT 1 FROM parts JOIN versions ON version=id WHERE parts.hash=?2 AND current=1)) LIMIT 1";
    let size: Option<u32> = db
        .query_row(sql, params![target, p.hash, upload], |r| r.get(0))
        .optional()?;
    if size != Some(p.len as u32) {
        return Ok(None);
    }
    Ok(crate::blocks::BlockStore::read(db, &p.hash, p.len as u32).ok())
}

fn masks(
    state: &Path,
    target: &str,
    plan: &Plan,
    count: usize,
    upload: bool,
) -> Result<Vec<Vec<u8>>> {
    let db = crate::blocks::open(state)?;
    db.execute(
        "DELETE FROM incoming WHERE updated < unixepoch()-604800",
        [],
    )?;
    crate::blocks::files::cleanup(&db)?;
    let mut masks = vec![vec![0; plan.len()]; count];
    let mut seen = BTreeSet::new();
    let mut next = 0;
    for (i, p) in plan.iter().enumerate() {
        if seen.insert(&p.hash) && lookup(&db, target, p, upload)?.is_none() {
            masks[next][i] = 1;
            next = (next + 1) % count;
        }
    }
    Ok(masks)
}

async fn receive(
    state: &Path,
    target: &str,
    plan: &Plan,
    mask: &[u8],
    streams: (&mut SendStream, &mut RecvStream),
    transfer: &Transfer,
    idle: Duration,
) -> Result<u64> {
    let (send, recv) = streams;
    timeout(idle, write_frame(send, mask)).await??;
    let mut db = crate::blocks::open(state)?;
    let mut bytes = 0;
    let mut batch = Vec::new();
    let mut remaining = mask.iter().filter(|&&v| v == 1).count();
    for (p, &wanted) in plan.iter().zip(mask) {
        if wanted == 0 {
            continue;
        }
        let network = crate::measure::start("receive");
        let data = read_payload_within(recv, p.len, idle).await?;
        drop(network.bytes(data.len() as u64));
        let verify = crate::measure::start("verify").bytes(p.len as u64);
        ensure!(
            data.len() == p.len && blake3::hash(&data).to_hex().as_str() == p.hash,
            "corrupt content block"
        );
        drop(verify);
        bytes += p.len as u64;
        transfer.progress(p.len, p.len);
        batch.push((&p.hash, data));
        remaining -= 1;
        if batch.len() == 8 || remaining == 0 {
            let wait = crate::measure::start("db_wait");
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            drop(wait);
            let _disk = crate::measure::start("publish")
                .bytes(batch.iter().map(|(_, data)| data.len() as u64).sum());
            let mut publisher = crate::blocks::BlockStore::default();
            for (hash, data) in batch.drain(..) {
                publisher.publish(&tx, hash, &data)?;
                tx.execute(
                    "INSERT OR REPLACE INTO incoming(target,hash,size) VALUES(?1,?2,?3)",
                    params![target, hash, data.len() as i64],
                )?;
            }
            tx.commit()?;
        }
    }
    Ok(bytes)
}

fn assemble(state: &Path, entry: &FileEntry, plan: &Plan, upload: bool) -> Result<NamedTempFile> {
    use std::io::Write;
    let db = crate::blocks::open(state)?;
    let dir = if upload {
        state.to_owned()
    } else {
        state.join("cache")
    };
    fs::create_dir_all(&dir)?;
    let mut out = NamedTempFile::new_in(dir)?;
    let mut hash = blake3::Hasher::new();
    for p in plan {
        let data = lookup(&db, &entry.hash, p, upload)?.context("missing block")?;
        hash.update(&data);
        out.write_all(&data)?;
    }
    ensure!(
        hash.finalize().to_hex().as_str() == entry.hash,
        "file hash mismatch"
    );
    out.as_file().sync_all()?;
    db.execute("DELETE FROM incoming WHERE target=?1", [&entry.hash])?;
    crate::blocks::files::cleanup(&db)?;
    Ok(out)
}

pub(super) async fn receive_upload(
    send: &mut SendStream,
    recv: &mut RecvStream,
    state: &Path,
    entry: &FileEntry,
    transfer: &Transfer,
) -> Result<NamedTempFile> {
    ensure!(supported(entry), "unsupported size");
    let plan = read_plan(recv, entry.size).await?;
    let mask = masks(state, &entry.hash, &plan, 1, true)?.pop().unwrap();
    receive(
        state,
        &entry.hash,
        &plan,
        &mask,
        (send, recv),
        transfer,
        IO_TIMEOUT,
    )
    .await?;
    finish(state, entry, plan, true).await
}

async fn finish(
    state: &Path,
    entry: &FileEntry,
    plan: Plan,
    upload: bool,
) -> Result<NamedTempFile> {
    let state = state.to_owned();
    let entry = entry.clone();
    tokio::task::spawn_blocking(move || assemble(&state, &entry, &plan, upload)).await?
}

// 只在首个完整清单到达后给其余来源短暂的并行机会。慢源不能阻挡健康源，
// 唯一可用的慢源仍享有完整连接和清单超时。取消时不留下后台写入任务。
#[cfg(test)]
async fn ready_sources<T>(attempts: [impl Future<Output = Option<T>>; 3]) -> Vec<T> {
    ready_with_grace(attempts, Duration::from_millis(80)).await
}
async fn ready_with_grace<T>(
    attempts: [impl Future<Output = Option<T>>; 3],
    grace: Duration,
) -> Vec<T> {
    let mut pending = attempts.map(|attempt| Some(Box::pin(attempt)));
    let mut ready = Vec::new();
    let mut deadline = None;
    for _ in 0..3 {
        let next = std::future::poll_fn(|cx| {
            for slot in &mut pending {
                if let Some(attempt) = slot
                    && let std::task::Poll::Ready(result) = attempt.as_mut().poll(cx)
                {
                    *slot = None;
                    return std::task::Poll::Ready(result);
                }
            }
            std::task::Poll::Pending
        });
        let result = match deadline {
            Some(limit) => match tokio::time::timeout_at(limit, next).await {
                Ok(value) => value,
                Err(_) => break,
            },
            None => next.await,
        };
        if let Some(source) = result {
            ready.push(source);
            deadline.get_or_insert_with(|| tokio::time::Instant::now() + grace);
        }
    }
    ready
}

#[tokio::test]
async fn source_grace_starts_only_after_success() {
    let mock = |delay, value| async move {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        value
    };
    let sources = timeout(
        Duration::from_secs(2),
        ready_sources([mock(8000, Some(3)), mock(1, Some(1)), mock(2, Some(2))]),
    )
    .await
    .unwrap();
    assert_eq!(sources, [1, 2]);
    assert_eq!(
        ready_sources([mock(1, None), mock(1, None), mock(100, Some(4))]).await,
        [4]
    );
}

// 多路并行只缩短单帧的等待时间。单源和上传仍保留正常 I/O 超时。
fn lane_idle(count: usize) -> Duration {
    if count > 1 {
        Duration::from_millis(1500)
    } else {
        IO_TIMEOUT
    }
}

struct Source<P> {
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    plan: P,
}
impl ReplicaClient<'_> {
    fn part_peers(&self) -> Result<Vec<Peer>> {
        let owner = (!self.origin.is_repository()
            && !Catalog::open(self.state)?.member_view()?.offline)
            .then_some(self.origin);
        let mut peers = owner
            .into_iter()
            .chain(self.candidates()?)
            .collect::<Vec<_>>();
        peers.sort_by_key(|peer| self.slow_parts(*peer));
        peers.truncate(3);
        Ok(peers)
    }

    fn slow_parts(&self, peer: Peer) -> bool {
        self.direct_peers
            .polls
            .slow_parts(self.replica.ticket.share, peer.id)
    }

    fn defer_parts(&self, peer: Peer) {
        self.direct_peers
            .polls
            .mark_slow_parts(self.replica.ticket.share, peer.id);
    }

    // 失败节点只作备选。当前轮没有健康清单时，仍然允许慢源完成。
    async fn sources<P: PartialEq + Clone, F: Future<Output = Result<Source<P>>>>(
        &self,
        peers: &[Peer],
        grace: Duration,
        fetch: impl Fn(Peer) -> F,
    ) -> Vec<(Peer, Source<P>)> {
        let mut choices = [Vec::new(), Vec::new()];
        for &peer in peers {
            choices[self.slow_parts(peer) as usize].push(peer);
        }
        let _wait = crate::measure::start("lanes");
        for group in choices {
            if group.is_empty() {
                continue;
            }
            let attempts = std::array::from_fn(|i| {
                let peer = group.get(i).copied();
                let fetch = &fetch;
                async move {
                    let peer = peer?;
                    Some((peer, fetch(peer).await.ok()?))
                }
            });
            let mut ready = ready_with_grace(attempts, grace).await;
            if ready.is_empty() {
                continue;
            }
            for peer in group {
                if !ready.iter().any(|(p, _)| p.id == peer.id) {
                    self.defer_parts(peer);
                }
            }
            // 不同版本可能选择不同的分块边界，禁止混用掩码。
            let plan = ready[0].1.plan.clone();
            ready.retain(|(_, source)| source.plan == plan);
            return ready;
        }
        Vec::new()
    }

    async fn part_connect(
        &self,
        endpoint: &Endpoint,
        peer: Peer,
        hosts: &[String],
    ) -> Result<Connection> {
        if peer.id == self.origin.id {
            routed_dial(endpoint, peer, hosts, self.direct_peers, peer.share).await
        } else {
            self.connect(endpoint, peer, &[]).await
        }
    }

    async fn part_source(
        &self,
        endpoint: &Endpoint,
        peer: Peer,
        hosts: &[String],
        entry: &FileEntry,
        adaptive: bool,
    ) -> Result<Source<Plan>> {
        let conn = self.part_connect(endpoint, peer, hosts).await?;
        let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
        let req = Request::File {
            adaptive,
            window: None,
            path: entry.path.clone(),
            hash: entry.hash.clone(),
            blocks: true,
            delta: false,
            offset: None,
        };
        write_frame(&mut send, &encode(&req, REQUEST_LIMIT)?).await?;
        ensure!(
            matches!(
                read_frame_within::<Response>(&mut recv, RESPONSE_LIMIT, INDEX_TIMEOUT).await?,
                Response::BlockPlan
            ),
            "no block service"
        );
        let _manifest = crate::measure::start("manifest");
        let plan = read_plan(&mut recv, entry.size).await?;
        Ok(Source {
            conn,
            send,
            recv,
            plan,
        })
    }

    pub(crate) async fn download_parts(
        &self,
        entry: &FileEntry,
        hosts: &[String],
    ) -> Result<(NamedTempFile, u64)> {
        let (plan, bytes, completed) = self.download_manifest(entry, hosts).await?;
        let out = finish(self.state, entry, plan, false).await?;
        if let Some(t) = completed {
            t.complete();
        }
        Ok((out, bytes))
    }

    pub(crate) async fn download_manifest(
        &self,
        entry: &FileEntry,
        hosts: &[String],
    ) -> Result<(Plan, u64, Option<Transfer>)> {
        let ep = endpoint(self.identity.clone(), None).await?;
        let selection = crate::measure::start("select");
        // v0.1.8 的中断下载没有布局标记。恢复时必须沿用旧边界才能复用已校验块。
        let adaptive = {
            let db = crate::blocks::open(self.state)?;
            db.execute("DELETE FROM adaptive_targets WHERE started < unixepoch()-604800 AND NOT EXISTS(SELECT 1 FROM incoming WHERE target=adaptive_targets.target)",[])?;
            let adaptive:bool=db.query_row("SELECT NOT EXISTS(SELECT 1 FROM incoming WHERE target=?1) OR EXISTS(SELECT 1 FROM adaptive_targets WHERE target=?1)",[&entry.hash],|row|row.get(0))?;
            if adaptive {
                db.execute(
                    "INSERT OR REPLACE INTO adaptive_targets(target) VALUES(?1)",
                    [&entry.hash],
                )?;
            }
            adaptive
        };
        let mut peers = self.part_peers()?;
        drop(selection);
        let fetch = |peer| self.part_source(&ep, peer, hosts, entry, adaptive);
        let grace = if entry.size > batch::FILE_LIMIT {
            Duration::from_secs(1)
        } else {
            Duration::from_millis(80)
        };
        let mut sources = self.sources(&peers, grace, fetch).await;
        let mut plan = sources.first().context("no block sources")?.1.plan.clone();
        let mut bytes = 0;
        let mut completed = None;
        // A failed lane must not discard work already committed by the others.
        // Each retry uses fewer sources and requests only still missing chunks.
        loop {
            let masks = masks(self.state, &entry.hash, &plan, sources.len(), false)?;
            // Keep the three lanes in the parent future. Aborting a JoinSet only
            // requests cancellation: a worker can still commit another SQLite
            // batch after a restarted receiver has already sampled the cache.
            let idle = lane_idle(sources.len());
            let mut lanes = std::mem::take(&mut sources).into_iter().zip(masks);
            type Lane = Option<((Peer, Source<Plan>), Vec<u8>)>;
            let receive_lane = |lane: Lane| async move {
                let ((peer, mut source), mask) = lane?;
                let transfer = self.direct_peers.transfers.start(
                    &self.origin.folder_id(),
                    source.conn.remote_id(),
                    entry,
                    false,
                );
                let result = receive(
                    self.state,
                    &entry.hash,
                    &source.plan,
                    &mask,
                    (&mut source.send, &mut source.recv),
                    &transfer,
                    idle,
                )
                .await;
                let _ = source.send.finish();
                Some((peer, result, transfer))
            };
            let (a, b, c) = tokio::join!(
                Box::pin(receive_lane(lanes.next())),
                Box::pin(receive_lane(lanes.next())),
                Box::pin(receive_lane(lanes.next())),
            );
            debug_assert!(lanes.next().is_none());
            let mut failed = false;
            for (peer, outcome, transfer) in [a, b, c].into_iter().flatten() {
                bytes += transfer.bytes();
                if outcome.is_err() {
                    self.defer_parts(peer);
                    peers.retain(|p| p.id != peer.id);
                    failed = true;
                }
                completed = Some(transfer);
            }
            if !failed {
                break;
            }
            sources = self.sources(&peers, grace, fetch).await;
            plan = sources
                .first()
                .context("all block sources disconnected")?
                .1
                .plan
                .clone();
        }
        ep.close().await;
        Ok((plan, bytes, completed))
    }
}
