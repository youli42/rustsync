//! v1 按同一已认证共享目录合批，下行只发送掩码指定的块。
use super::*;
pub(crate) const FILE_LIMIT: u64 = 1024 * 1024;
pub(crate) const BATCH_LIMIT: u64 = 8 * FILE_LIMIT;
pub(crate) const COUNT: usize = 32;
const VERSION: u8 = 1;
type OpenFile = (FileEntry, fs::File);
struct Prepared {
    entry: FileEntry,
    plan: Plan,
    chunks: Vec<Vec<u8>>,
}

fn prepare((entry, file): OpenFile) -> Result<Prepared> {
    use std::io::Read;
    let mut hash = blake3::Hasher::new();
    let mut chunks = Vec::new();
    let mut plan = Plan::new();
    let mut size = 0;
    for part in crate::chunking::stream(file.take(entry.size + 1), entry.size, false) {
        let data = part?.data;
        hash.update(&data);
        size += data.len() as u64;
        plan.push(Part {
            hash: blake3::hash(&data).to_string(),
            len: data.len(),
        });
        chunks.push(data);
    }
    ensure!(
        size == entry.size && hash.finalize().to_hex().as_str() == entry.hash,
        "批次源文件已变化"
    );
    Ok(Prepared {
        entry,
        plan,
        chunks,
    })
}

pub(in crate::network) async fn serve(
    files: Vec<(String, String, u64)>,
    content: Content<'_>,
    transfers: &Transfers,
    device: EndpointId,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> Result<()> {
    ensure!(
        (1..=COUNT).contains(&files.len())
            && files
                .iter()
                .all(|(_, _, size)| (1..=FILE_LIMIT).contains(size))
            && files.iter().map(|f| f.2).sum::<u64>() <= BATCH_LIMIT,
        "文件批次超限"
    );
    let id = match content {
        Content::Origin(_, id) | Content::Replica(_, id) => id,
    };
    #[cfg(test)]
    let mut fault = fault_tests::fault(&content);
    #[cfg(test)]
    fault_tests::interrupt(&mut fault, None).await?;
    let mut prepared = Vec::new();
    for pair in files.chunks(2) {
        let mut jobs = Vec::new();
        for (path, hash, size) in pair {
            let file = match content {
                Content::Origin(share, _) => {
                    let entry = share.entry(path, hash).context("文件已变化")?;
                    ensure!(entry.size == *size, "大小已变化");
                    let body = share.open(&entry)?;
                    (entry, body)
                }
                Content::Replica(state, share) => {
                    let cat = Catalog::open(state)?;
                    let entry = cat.readable_entry(share, path, hash)?;
                    ensure!(entry.size == *size, "大小已变化");
                    cat.replica_file(share, path, hash)?
                }
            };
            ensure!(file.0.size == *size, "大小已变化");
            jobs.push(tokio::task::spawn_blocking(move || prepare(file)));
        }
        for job in jobs {
            prepared.push(job.await??);
        }
    }
    let plans: Vec<_> = prepared.iter().map(|p| &p.plan).collect();
    write_frame(
        send,
        &encode(&Response::BlockBatch { version: VERSION }, REQUEST_LIMIT)?,
    )
    .await?;
    write_frame(send, &encode(&plans, 128 * 1024)?).await?;
    let count = plans.iter().map(|p| p.len()).sum();
    let mask = read_payload_within(recv, count, INDEX_TIMEOUT).await?;
    ensure!(
        mask.len() == count && mask.iter().all(|bit| *bit <= 1),
        "无效的批量掩码"
    );
    let mut bits = mask.into_iter();
    for file in prepared {
        let transfer = transfers.start(&presence::share_label(id), device, &file.entry, true);
        for data in file.chunks {
            let want = bits.next() == Some(1);
            if want {
                #[cfg(test)]
                fault_tests::interrupt(&mut fault, Some(())).await?;
                write_frame(send, &data).await?;
            }
            transfer.progress(data.len(), if want { data.len() } else { 0 });
        }
        transfer.complete_sent_part();
    }
    Ok(())
}

// 生命周期限于一次文件夹同步。旧节点拒绝新请求时，当轮余下文件继续走单文件协议。
#[derive(Default)]
pub(crate) struct Session {
    endpoint: Option<Endpoint>,
    connections: BTreeMap<EndpointId, Connection>,
    pub disabled: bool,
}
impl Session {
    pub async fn close(&mut self) {
        self.connections.clear();
        if let Some(ep) = self.endpoint.take() {
            ep.close().await;
        }
    }
    pub async fn fetch(
        &mut self,
        client: &ReplicaClient<'_>,
        hosts: &[String],
        files: &[&FileEntry],
    ) -> Result<(Vec<Plan>, u64)> {
        let req = Request::BlockBatch {
            version: VERSION,
            files: files
                .iter()
                .map(|f| (f.path.clone(), f.hash.clone(), f.size))
                .collect(),
        };
        let frame = encode(&req, REQUEST_LIMIT)?;
        if self.endpoint.is_none() {
            self.endpoint = Some(endpoint(client.identity.clone(), None).await?);
        }
        let ep = self.endpoint.as_ref().unwrap();
        let selection = crate::measure::start("select");
        let mut peers = client.part_peers()?;
        drop(selection);
        let mut total = 0;
        loop {
            let connections = &self.connections;
            let frame = &frame;
            let fetch = |peer: Peer| async move {
                let conn = match connections.get(&peer.id) {
                    Some(conn) if conn.close_reason().is_none() => conn.clone(),
                    _ => client.part_connect(ep, peer, hosts).await?,
                };
                offer(conn, frame, files).await
            };
            let mut sources = client.sources(&peers, Duration::from_secs(1), fetch).await;
            let plans = sources.first().context("没有可用批量清单")?.1.plan.clone();
            let idle = lane_idle(sources.len());
            let masks = distribute(client.state, files, &plans, sources.len())?;
            let mut lanes = sources.drain(..).zip(masks);
            type Lane = Option<((Peer, Source<Vec<Plan>>), Vec<u8>)>;
            let recv = |lane: Lane| async move {
                let ((peer, mut source), mask) = lane?;
                let mut bytes = 0;
                let result =
                    receive_batch(client, files, &mut source, mask, idle, &mut bytes).await;
                Some((peer, source.conn, result, bytes))
            };
            let (a, b, c) = tokio::join!(
                Box::pin(recv(lanes.next())),
                Box::pin(recv(lanes.next())),
                Box::pin(recv(lanes.next())),
            );
            let mut failed = false;
            for (peer, conn, result, bytes) in [a, b, c].into_iter().flatten() {
                total += bytes;
                if result.is_ok() {
                    self.connections.insert(peer.id, conn);
                } else {
                    self.connections.remove(&peer.id);
                    client.defer_parts(peer);
                    peers.retain(|p| p.id != peer.id);
                    failed = true;
                }
            }
            if !failed {
                return Ok((plans, total));
            }
            // 所有并发写入已结束，重新读取已验证的块，只向剩余节点请求缺口。
            ensure!(!peers.is_empty(), "批量传输来源均已中断");
        }
    }
}

async fn offer(conn: Connection, frame: &[u8], files: &[&FileEntry]) -> Result<Source<Vec<Plan>>> {
    let manifest = crate::measure::start("manifest");
    let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
    write_frame(&mut send, frame).await?;
    ensure!(
        matches!(
            read_frame_within::<Response>(&mut recv, REQUEST_LIMIT, INDEX_TIMEOUT).await?,
            Response::BlockBatch { version: VERSION }
        ),
        "对端不支持批量清单"
    );
    let plans: Vec<Plan> = read_frame_within(&mut recv, 128 * 1024, INDEX_TIMEOUT).await?;
    ensure!(plans.len() == files.len(), "清单数量不符");
    for (entry, plan) in files.iter().zip(&plans) {
        page_end(plan, 0, entry.size)?;
    }
    drop(manifest);
    Ok(Source {
        conn,
        send,
        recv,
        plan: plans,
    })
}

fn distribute(
    state: &Path,
    files: &[&FileEntry],
    plans: &[Plan],
    count: usize,
) -> Result<Vec<Vec<u8>>> {
    let mut seen = BTreeSet::new();
    let db = crate::blocks::open(state)?;
    let mut masks = vec![vec![0; plans.iter().map(Vec::len).sum()]; count];
    let mut next = 0;
    let mut index = 0;
    for (entry, plan) in files.iter().zip(plans) {
        for part in plan {
            if seen.insert(&part.hash) && lookup(&db, &entry.hash, part, false)?.is_none() {
                masks[next][index] = 1;
                next = (next + 1) % count;
            }
            index += 1;
        }
    }
    Ok(masks)
}

async fn receive_batch(
    client: &ReplicaClient<'_>,
    files: &[&FileEntry],
    source: &mut Source<Vec<Plan>>,
    mask: Vec<u8>,
    idle: Duration,
    bytes: &mut u64,
) -> Result<()> {
    timeout(idle, write_frame(&mut source.send, &mask)).await??;
    source.send.finish()?;
    let mut bits = mask.into_iter();
    let mut db = crate::blocks::open(client.state)?;
    let mut pending = Vec::new();
    for (entry, plan) in files.iter().zip(&source.plan) {
        let transfer = client.direct_peers.transfers.start(
            &client.origin.folder_id(),
            source.conn.remote_id(),
            entry,
            false,
        );
        for part in plan {
            if bits.next() != Some(1) {
                continue;
            }
            let receive = crate::measure::start("receive");
            let data = match read_payload_within(&mut source.recv, part.len, idle).await {
                Ok(data) => data,
                Err(error) => {
                    persist(&mut db, &mut pending)?;
                    return Err(error);
                }
            };
            drop(receive.bytes(data.len() as u64));
            let verify = crate::measure::start("verify").bytes(part.len as u64);
            ensure!(
                data.len() == part.len && blake3::hash(&data).to_hex().as_str() == part.hash,
                "损坏的批量数据块"
            );
            drop(verify);
            #[cfg(test)]
            if *bytes == 0 && idle == IO_TIMEOUT {
                eprintln!("RS_SINGLE_VERIFIED {}", fault_tests::micros());
            }
            *bytes += data.len() as u64;
            transfer.progress(part.len, part.len);
            pending.push((&entry.hash, &part.hash, data));
            if pending.len() == 32 {
                persist(&mut db, &mut pending)?;
            }
        }
        transfer.complete_sent_part();
    }
    persist(&mut db, &mut pending)?;
    Ok(())
}

fn persist(
    db: &mut rusqlite::Connection,
    pending: &mut Vec<(&String, &String, Vec<u8>)>,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let wait = crate::measure::start("db_wait");
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    drop(wait);
    let _disk = crate::measure::start("publish")
        .bytes(pending.iter().map(|(_, _, b)| b.len() as u64).sum());
    let items = pending
        .iter()
        .map(|(_, hash, data)| (hash.as_str(), data.as_slice()))
        .collect::<Vec<_>>();
    crate::blocks::BlockStore::publish_batch(&tx, &items)?;
    for (target, hash, data) in pending.drain(..) {
        tx.prepare_cached("INSERT OR REPLACE INTO adaptive_targets(target) VALUES(?1)")?
            .execute([target])?;
        tx.prepare_cached("INSERT OR REPLACE INTO incoming(target,hash,size) VALUES(?1,?2,?3)")?
            .execute(params![target, hash, data.len() as i64])?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
pub(in crate::network) mod fault_tests;
