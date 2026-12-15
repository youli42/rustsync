//! Authenticated random reads. FastCDC boundaries are not BLAKE3 subtree
//! boundaries. Use aligned 64 KiB subtrees on the wire and verify their chaining
//! values against the existing RS3 file digest before exposing even one byte.
use super::*;
use blake3::hazmat::{HasherExt, Mode, merge_subtrees_non_root, merge_subtrees_root};
use rusqlite::{OptionalExtension, params};
use std::io::{Read, Seek, SeekFrom};

const UNIT: usize = 64 * 1024;
pub(crate) const WINDOW: usize = 8 * 1024 * 1024;
const MAX_UNITS: usize = WINDOW / UNIT + 1;

#[derive(Serialize, Deserialize, Clone, Copy)]
pub(super) struct Window {
    first: u32,
    count: u32,
    manifest: bool,
}

fn leaf(index: usize, data: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.set_input_offset((index * UNIT) as u64)
        .update(data)
        .finalize_non_root()
}

fn reduce(nodes: &[[u8; 32]], root: bool) -> [u8; 32] {
    if nodes.len() == 1 {
        return nodes[0];
    }
    let cut = nodes.len().next_power_of_two() / 2;
    let left = reduce(&nodes[..cut], false);
    let right = reduce(&nodes[cut..], false);
    if root {
        *merge_subtrees_root(&left, &right, Mode::Hash).as_bytes()
    } else {
        merge_subtrees_non_root(&left, &right, Mode::Hash)
    }
}

fn units(size: u64) -> usize {
    size.div_ceil(UNIT as u64) as usize
}
fn unit_len(size: u64, index: usize) -> usize {
    (size - index as u64 * UNIT as u64).min(UNIT as u64) as usize
}
fn valid(plan: &[u8], size: u64, hash: &str) -> bool {
    let (nodes, rest) = plan.as_chunks::<32>();
    rest.is_empty()
        && nodes.len() >= 2
        && nodes.len() == units(size)
        && blake3::Hash::from_bytes(reduce(nodes, true))
            .to_hex()
            .as_str()
            == hash
}

fn manifest(file: &mut fs::File, size: u64, hash: &str) -> Result<Vec<u8>> {
    let mut plan = Vec::with_capacity(units(size) * 32);
    let mut data = vec![0; UNIT];
    file.rewind()?;
    for i in 0..units(size) {
        let buf = &mut data[..unit_len(size, i)];
        file.read_exact(buf)?;
        plan.extend_from_slice(&leaf(i, buf));
    }
    ensure!(valid(&plan, size, hash), "source changed");
    Ok(plan)
}

pub(super) async fn serve(
    source: Source,
    entry: &FileEntry,
    w: Window,
    send: &mut SendStream,
    recv: &mut RecvStream,
    transfer: &Transfer,
) -> Result<()> {
    let first = w.first as usize;
    let count = w.count as usize;
    w.validate(entry)?;
    write_frame(send, &encode(&Response::ReadWindow, RESPONSE_LIMIT)?).await?;
    let (mut file, blocks) = match source {
        Source::File(mut file) => {
            if w.manifest {
                let size = entry.size;
                let hash = entry.hash.clone();
                let (source, plan) = tokio::task::spawn_blocking(move || -> Result<_> {
                    let plan = manifest(&mut file, size, &hash)?;
                    Ok((file, plan))
                })
                .await??;
                file = source;
                write_frame(send, &plan).await?;
            }
            (Some(tokio::fs::File::from_std(file)), Vec::new())
        }
        Source::Blocks { plan, data } => {
            if w.manifest {
                write_frame(send, &plan).await?
            }
            (None, data)
        }
    };
    let mask = read_payload_within(recv, count, INDEX_TIMEOUT).await?;
    ensure!(
        mask.len() == count && mask.iter().all(|&b| b <= 1),
        "invalid block mask"
    );

    let mut buffer = vec![0; UNIT];
    for (i, wanted) in mask.into_iter().enumerate() {
        if wanted == 0 {
            continue;
        }
        let pos = first + i;
        let n = unit_len(entry.size, pos);
        if let Some(source) = file.as_mut() {
            tokio::io::AsyncSeekExt::seek(source, SeekFrom::Start((pos * UNIT) as u64)).await?;
            source.read_exact(&mut buffer[..n]).await?;
            write_frame(send, &buffer[..n]).await?;
        } else {
            write_frame(send, &blocks[i * UNIT..i * UNIT + n]).await?;
        }
        transfer.progress(n, n);
    }
    Ok(())
}

// Independent of snapshot/history retention. Limit cached data to 1024 blocks
// per repository. Each completed block commits before reading the next frame.
fn cache(state: &Path) -> Result<rusqlite::Connection> {
    let path = state.join("read-ranges.sqlite3");
    if let Ok(meta) = path.symlink_metadata() {
        ensure!(meta.is_file(), "invalid read cache")
    }
    let db = rusqlite::Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch("PRAGMA auto_vacuum=FULL; CREATE TABLE IF NOT EXISTS plans(hash TEXT PRIMARY KEY,plan BLOB NOT NULL);
        CREATE TABLE IF NOT EXISTS slices(hash TEXT NOT NULL,idx INTEGER NOT NULL,data BLOB NOT NULL,PRIMARY KEY(hash,idx));")?;
    Ok(db)
}
pub(crate) fn cache_size(state: &Path) -> u64 {
    state
        .join("read-ranges.sqlite3")
        .symlink_metadata()
        .ok()
        .filter(|m| m.is_file())
        .map_or(0, |m| m.len())
}

pub(crate) fn empty(state: &Path) -> Result<()> {
    if cache_size(state) > 0 {
        cache(state)?.execute_batch(
            "BEGIN IMMEDIATE; DELETE FROM slices; DELETE FROM plans; COMMIT; VACUUM;",
        )?;
    }
    Ok(())
}

pub(crate) fn forget(state: &Path, hash: &str) -> Result<()> {
    if state.join("read-ranges.sqlite3").exists() {
        cache(state)?.execute("DELETE FROM slices WHERE hash=?1", [hash])?;
    }
    Ok(())
}

struct ReadWindow {
    first: usize,
    blocks: Vec<Option<Vec<u8>>>,
    plan: Option<Vec<u8>>,
}
impl ReadWindow {
    fn load(state: &Path, entry: &FileEntry, first: usize, count: usize) -> Result<Self> {
        let db = cache(state)?;
        let plan: Option<Vec<u8>> = db
            .query_row("SELECT plan FROM plans WHERE hash=?1", [&entry.hash], |r| {
                r.get(0)
            })
            .optional()?;
        let mut this = Self {
            first,
            blocks: vec![None; count],
            plan: plan.filter(|p| valid(p, entry.size, &entry.hash)),
        };
        if this.plan.is_some() {
            let mut stmt =
                db.prepare("SELECT idx,data FROM slices WHERE hash=?1 AND idx>=?2 AND idx<?3")?;
            let mut rows = stmt.query(params![entry.hash, first as i64, (first + count) as i64])?;
            while let Some(row) = rows.next()? {
                let idx = usize::try_from(row.get::<_, i64>(0)?)?;
                let data: Vec<u8> = row.get(1)?;
                if this.check(entry, idx, &data) {
                    this.blocks[idx - first] = Some(data)
                }
            }
        }
        Ok(this)
    }
    fn check(&self, entry: &FileEntry, idx: usize, data: &[u8]) -> bool {
        data.len() == unit_len(entry.size, idx)
            && self
                .plan
                .as_ref()
                .is_some_and(|p| p[idx * 32..idx * 32 + 32] == leaf(idx, data))
    }
    fn done(&self) -> bool {
        self.blocks.iter().all(Option::is_some)
    }
    fn extract(self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(len);
        let mut skip = (offset % UNIT as u64) as usize;
        for data in self.blocks {
            let data = data.context("missing read block")?;
            let tail = &data[skip..];
            out.extend_from_slice(&tail[..tail.len().min(len - out.len())]);
            skip = 0;
        }
        ensure!(out.len() == len, "short read");
        Ok(out)
    }

    async fn receive(
        &mut self,
        client: &ReplicaClient<'_>,
        conn: Connection,
        entry: &FileEntry,
    ) -> Result<bool> {
        let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
        let w = Window {
            first: self.first as u32,
            count: self.blocks.len() as u32,
            manifest: self.plan.is_none(),
        };
        // Older peers ignore window and respond BlockPlan. Never treat a
        // legacy list of individual chunk hashes as proof of the RS3 root.
        let req = Request::File {
            path: entry.path.clone(),
            hash: entry.hash.clone(),
            blocks: true,
            window: Some(w),
            delta: false,
            offset: None,
        };
        write_frame(&mut send, &encode(&req, REQUEST_LIMIT)?).await?;
        match read_frame_within::<Response>(&mut recv, RESPONSE_LIMIT, INDEX_TIMEOUT).await? {
            Response::BlockPlan | Response::File => return Ok(false),
            Response::ReadWindow => {}
            _ => bail!("range unavailable"),
        }
        let db = cache(client.state)?;
        if w.manifest {
            let plan =
                read_payload_within(&mut recv, units(entry.size) * 32, INDEX_TIMEOUT).await?;
            ensure!(
                valid(&plan, entry.size, &entry.hash),
                "invalid range manifest"
            );
            db.execute(
                "INSERT OR REPLACE INTO plans VALUES(?1,?2)",
                params![entry.hash, plan],
            )?;
            db.execute("DELETE FROM plans WHERE rowid IN (SELECT rowid FROM (SELECT rowid,sum(length(plan)) OVER (ORDER BY rowid DESC) AS total FROM plans) WHERE total>16777216)",[])?;
            self.plan = Some(plan);
        }
        let transfer = client.direct_peers.transfers.start(
            &client.origin.folder_id(),
            conn.remote_id(),
            entry,
            false,
        );
        let mask: Vec<_> = self.blocks.iter().map(|b| u8::from(b.is_none())).collect();
        write_frame(&mut send, &mask).await?;
        send.finish()?;
        for (i, wanted) in mask.into_iter().enumerate() {
            if wanted == 0 {
                continue;
            }
            let idx = self.first + i;
            let data = read_payload(&mut recv, unit_len(entry.size, idx)).await?;
            ensure!(self.check(entry, idx, &data), "corrupt range block");
            db.execute(
                "INSERT OR REPLACE INTO slices VALUES(?1,?2,?3)",
                params![entry.hash, idx as i64, data],
            )?;
            db.execute("DELETE FROM slices WHERE rowid <= (SELECT rowid FROM slices ORDER BY rowid DESC LIMIT 1 OFFSET 1024)",[])?;
            transfer.progress(data.len(), data.len());
            self.blocks[i] = Some(data);
        }
        transfer.complete_sent_part();
        Ok(true)
    }
}

pub(crate) fn local_range(
    state: &Path,
    entry: &FileEntry,
    offset: u64,
    len: usize,
) -> Result<Option<Vec<u8>>> {
    ensure!(
        (1..=WINDOW).contains(&len)
            && offset
                .checked_add(len as u64)
                .is_some_and(|end| end <= entry.size),
        "读取范围无效"
    );
    let first = (offset / UNIT as u64) as usize;
    let window = Window {
        first: first as u32,
        count: (units(offset + len as u64) - first) as u32,
        manifest: false,
    };
    if let Some(Source::Blocks { data, .. }) = window.load_store(state, entry)? {
        let skip = (offset % UNIT as u64) as usize;
        return Ok(Some(data[skip..skip + len].to_vec()));
    }
    Ok(None)
}

impl ReplicaClient<'_> {
    pub(crate) async fn read_window(
        &self,
        entry: &FileEntry,
        offset: u64,
        len: usize,
    ) -> Result<Option<Vec<u8>>> {
        ensure!(
            parts::supported(entry)
                && (1..=WINDOW).contains(&len)
                && offset
                    .checked_add(len as u64)
                    .is_some_and(|end| end <= entry.size),
            "invalid read range"
        );
        let first = (offset / UNIT as u64) as usize;
        let count = units(offset + len as u64) - first;
        let mut read = ReadWindow::load(self.state, entry, first, count)?;
        if read.done() {
            return read.extract(offset, len).map(Some);
        }
        let ep = endpoint(self.identity.clone(), None).await?;
        let mut legacy = false;
        let mut last = None;
        for _ in 0..2 {
            for peer in self.candidates()?.into_iter().take(peer::MAX_ROUTES) {
                let result = async {
                    let conn = self.connect(&ep, peer, &[]).await?;
                    read.receive(self, conn, entry).await
                }
                .await;
                match result {
                    Ok(true) => return read.extract(offset, len).map(Some),
                    Ok(false) => legacy = true,
                    Err(e) => last = Some(e),
                }
            }
            if legacy {
                break;
            }
        }
        if legacy {
            Ok(None)
        } else {
            Err(last.unwrap_or_else(|| crate::folder::MissingBody.into()))
        }
    }
}

// One index per retained version. Store FastCDC starts alongside BLAKE3
// subtree hashes, so seeking never requires reconstructing the file.
#[derive(Default)]
pub(crate) struct BlockIndex {
    offsets: Vec<u8>,
    plan: Vec<u8>,
    tail: Vec<u8>,
    size: u64,
}
impl BlockIndex {
    pub(crate) fn push(&mut self, mut part: &[u8]) {
        self.offsets.extend_from_slice(&self.size.to_le_bytes());
        self.size += part.len() as u64;
        while !part.is_empty() {
            let n = part.len().min(UNIT - self.tail.len());
            self.tail.extend_from_slice(&part[..n]);
            part = &part[n..];
            if self.tail.len() == UNIT {
                self.flush_leaf()
            }
        }
    }
    fn flush_leaf(&mut self) {
        self.plan
            .extend_from_slice(&leaf(self.plan.len() / 32, &self.tail));
        self.tail.clear();
    }
    pub(crate) fn store(
        mut self,
        tx: &rusqlite::Connection,
        version: i64,
        entry: &FileEntry,
    ) -> Result<()> {
        if !self.tail.is_empty() {
            self.flush_leaf()
        }
        ensure!(
            self.size == entry.size && valid(&self.plan, entry.size, &entry.hash),
            "invalid range index"
        );
        tx.execute(
            "INSERT OR REPLACE INTO range_index(version,starts,plan) VALUES(?1,?2,?3)",
            params![version, self.offsets, self.plan],
        )?;
        Ok(())
    }
}
pub(super) enum Source {
    File(fs::File),
    Blocks { plan: Vec<u8>, data: Vec<u8> },
}

impl Window {
    fn validate(self, entry: &FileEntry) -> Result<()> {
        ensure!(
            parts::supported(entry)
                && (1..=MAX_UNITS).contains(&(self.count as usize))
                && self
                    .first
                    .checked_add(self.count)
                    .is_some_and(|end| end as usize <= units(entry.size)),
            "invalid block window"
        );
        Ok(())
    }

    pub(super) fn load_store(self, state: &Path, entry: &FileEntry) -> Result<Option<Source>> {
        self.validate(entry)?;
        if !state.join("blocks.sqlite3").is_file() {
            return Ok(None);
        }
        let mut db = crate::blocks::open(state)?;
        let tx = db.transaction()?;
        let Some(version) = tx
            .query_row(
                "SELECT id FROM versions WHERE current=1 AND hash=?1 AND size=?2 AND id NOT IN (SELECT version FROM plain_versions) LIMIT 1",
                params![entry.hash, entry.size as i64],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM range_index WHERE version=?1)",
            [version],
            |row| row.get::<_, bool>(0),
        )? {
            // Upgrade pre-existing block stores once, with no temporary file.
            let mut index = BlockIndex::default();
            let mut stmt = tx.prepare(
                "SELECT data FROM parts JOIN blocks USING(hash) WHERE version=?1 ORDER BY seq",
            )?;
            let mut rows = stmt.query([version])?;
            while let Some(row) = rows.next()? {
                let bytes = row.get_ref(0)?.as_blob().context("missing source block")?;
                ensure!(
                    !bytes.is_empty() && bytes.len() <= 262144,
                    "invalid source block"
                );
                index.push(bytes);
            }
            index.store(&tx, version, entry)?;
        }
        let (starts, plan): (Vec<u8>, Vec<u8>) = tx.query_row(
            "SELECT starts,plan FROM range_index WHERE version=?1",
            [version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (starts, tail) = starts.as_chunks::<8>();
        ensure!(
            tail.is_empty() && !starts.is_empty() && valid(&plan, entry.size, &entry.hash),
            "bad range index"
        );
        let begin = self.first as u64 * UNIT as u64;
        let end = ((self.first + self.count) as u64 * UNIT as u64).min(entry.size);
        let seq = starts
            .partition_point(|v| u64::from_le_bytes(*v) <= begin)
            .checked_sub(1)
            .context("missing range start")?;
        let mut data = Vec::with_capacity((end - begin) as usize);
        {
            let mut stmt=tx.prepare("SELECT hash,data,seq FROM parts JOIN blocks USING(hash) WHERE version=?1 AND seq>=?2 ORDER BY seq")?;
            let mut rows = stmt.query(params![version, seq as i64])?;
            for (i, start) in starts.iter().enumerate().skip(seq) {
                let start = u64::from_le_bytes(*start);
                if start >= end {
                    break;
                }
                let row = rows.next()?.context("missing source block")?;
                let bytes = row.get_ref(1)?.as_blob().context("invalid source block")?;
                ensure!(
                    row.get::<_, i64>(2)? == i as i64
                        && bytes.len() <= 262144
                        && blake3::hash(bytes).to_hex().as_str() == row.get::<_, String>(0)?,
                    "corrupt source block"
                );
                let skip = begin.saturating_sub(start) as usize;
                let limit = bytes.len().min((end - start) as usize);
                ensure!(skip < limit, "bad block offset");
                data.extend_from_slice(&bytes[skip..limit]);
            }
        }
        ensure!(data.len() as u64 == end - begin, "incomplete window");
        for (i, bytes) in data.chunks(UNIT).enumerate() {
            let idx = self.first as usize + i;
            ensure!(
                plan[idx * 32..idx * 32 + 32] == leaf(idx, bytes),
                "bad window data"
            );
        }
        tx.commit()?;
        Ok(Some(Source::Blocks { plan, data }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plans_bind_block_order_position_and_short_tail() {
        for size in [2 * UNIT, 2 * UNIT + 1, 3 * UNIT, 5 * UNIT + 71, 8 * UNIT] {
            let mut data = vec![0; size];
            blake3::Hasher::new().finalize_xof().fill(&mut data);
            let hash = blake3::hash(&data).to_string();
            let mut plan: Vec<_> = data
                .chunks(UNIT)
                .enumerate()
                .flat_map(|(i, chunk)| leaf(i, chunk))
                .collect();
            assert!(valid(&plan, size as u64, &hash));
            assert!(!valid(&plan[..plan.len() - 1], size as u64, &hash));
            plan.rotate_left(32);
            assert!(!valid(&plan, size as u64, &hash));
            assert_ne!(leaf(0, &data[..UNIT]), leaf(1, &data[..UNIT]));
        }
    }
}
