//! 巡检使用只读连接。修复只允许覆盖仍有引用且哈希已核对的块。
use super::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Seek, SeekFrom},
};

#[derive(Debug, Serialize)]
pub struct Damage {
    pub hash: String,
    pub size: Option<u32>,
    pub current: usize,
    pub history: usize,
    pub snapshots: usize,
    pub trash: usize,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct RepairReport {
    pub damaged_before: usize,
    pub repaired: usize,
    pub remaining: Vec<Damage>,
    pub issues: Vec<String>,
}

fn readonly(directory: &Path) -> Result<Connection> {
    let state = directory.canonicalize()?.join(".RustSync");
    let file = state.join("blocks.sqlite3");
    ensure!(
        state.canonicalize()? == state && file.symlink_metadata()?.is_file(),
        "分块库路径异常"
    );
    let db = Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(10))?;
    check_format(&db)?;
    Ok(db)
}

/// 核对块地址及所有相关版本，快照别名和回收站分别计数。
pub fn audit(directory: &Path) -> Result<Vec<Damage>> {
    let mut db = readonly(directory)?;
    let tx = db.transaction()?;
    let mut result = Vec::new();
    let mut refs=tx.prepare("SELECT r.hash,b.size FROM (SELECT hash FROM parts UNION SELECT chunk FROM object_parts) r LEFT JOIN blocks b ON b.hash=r.hash")?;
    let mut rows = refs.query([])?;
    while let Some(row) = rows.next()? {
        let hash: String = row.get(0)?;
        let size = row
            .get::<_, Option<i64>>(1)?
            .and_then(|n| u32::try_from(n).ok());
        let Err(error) = size
            .context("块索引缺失或长度异常")
            .and_then(|n| BlockStore::read(&tx, &hash, n))
        else {
            continue;
        };
        let (current,history)=tx.query_row("SELECT count(DISTINCT CASE WHEN v.current=1 THEN v.id END),count(DISTINCT CASE WHEN v.current=0 THEN v.id END) FROM parts p JOIN versions v ON p.version=v.id WHERE p.hash=?1",[&hash],|r|Ok((r.get::<_,i64>(0)? as usize,r.get::<_,i64>(1)? as usize)))?;
        let (snapshots,trash)=tx.query_row("WITH owners AS (SELECT DISTINCT e.snapshot AS id FROM snapshot_entries e JOIN object_parts p ON p.object=e.object WHERE p.chunk=?1)
        SELECT count(CASE WHEN trash=0 THEN 1 END),count(CASE WHEN trash=1 THEN 1 END) FROM snapshots WHERE id IN (SELECT id FROM owners UNION SELECT snapshot FROM snapshot_aliases WHERE owner IN (SELECT id FROM owners))",[&hash],|r|Ok((r.get::<_,i64>(0)? as usize,r.get::<_,i64>(1)? as usize)))?;
        result.push(Damage {
            hash,
            size,
            current,
            history,
            snapshots,
            trash,
            error: error.to_string(),
        });
    }
    Ok(result)
}

fn put(db: &mut Connection, hash: &str, data: &[u8]) -> Result<()> {
    ensure!(
        (1..=262144).contains(&data.len()) && blake3::hash(data).to_hex().as_str() == hash,
        "来源块校验失败"
    );
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure!(tx.query_row("SELECT EXISTS(SELECT 1 FROM parts WHERE hash=?1) OR EXISTS(SELECT 1 FROM object_parts WHERE chunk=?1)",[hash],|r|r.get::<_,bool>(0))?,"引用已改变");
    BlockStore::default().publish(&tx, hash, data)?;
    tx.execute(
        "INSERT INTO blocks VALUES(?1,?2) ON CONFLICT(hash) DO UPDATE SET size=excluded.size",
        params![hash, data.len() as u32],
    )?;
    BlockStore::read(&tx, hash, data.len() as u32)?;
    tx.commit()?;
    Ok(())
}

fn finish(directory: &Path, initial: &[Damage], issues: Vec<String>) -> Result<RepairReport> {
    let remaining = audit(directory)?;
    let repaired = initial
        .iter()
        .filter(|item| !remaining.iter().any(|left| left.hash == item.hash))
        .count();
    Ok(RepairReport {
        damaged_before: initial.len(),
        repaired,
        remaining,
        issues,
    })
}

/// 显式指定可信设备的挂载副本。只读访问来源，缺失或损坏时保留目标的引用。
pub fn repair_from(directory: &Path, trusted: &Path) -> Result<RepairReport> {
    let initial = audit(directory)?;
    let source = match readonly(trusted) {
        Ok(db) => db,
        Err(error) => return finish(directory, &initial, vec![format!("来源不可用：{error}")]),
    };
    let mut db = open(&directory.canonicalize()?.join(".RustSync"))?;
    let mut issues = Vec::new();
    for item in &initial {
        let copy = || -> Result<Vec<u8>> {
            let n =
                source.query_row("SELECT size FROM blocks WHERE hash=?1", [&item.hash], |r| {
                    r.get(0)
                })?;
            BlockStore::read(&source, &item.hash, n)
        };
        if let Err(error) = copy().and_then(|data| put(&mut db, &item.hash, &data)) {
            issues.push(format!("{}：{error}", item.hash));
        }
    }
    finish(directory, &initial, issues)
}

// 块表本身可能损坏。使用版本独立保存的起点，绝不累加可疑的块长。
// 旧版本没有范围索引时，从已验证的整文件重切，仅采用哈希匹配的块。
fn repair_body(
    db: &mut Connection,
    body: &mut File,
    version: i64,
    size: u64,
    wanted: &mut BTreeMap<String, usize>,
    repaired: &mut BTreeSet<String>,
) -> Result<()> {
    let starts: Option<Vec<u8>> = db
        .query_row(
            "SELECT starts FROM range_index WHERE version=?1",
            [version],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(bytes) = starts {
        let (offsets, tail) = bytes.as_chunks::<8>();
        if tail.is_empty() {
            for (hash, &seq) in wanted.iter() {
                let Some(&start) = offsets.get(seq) else {
                    continue;
                };
                let start = u64::from_le_bytes(start);
                let end = offsets
                    .get(seq + 1)
                    .copied()
                    .map(u64::from_le_bytes)
                    .unwrap_or(size);
                if end > size || !(1..=262144).contains(&end.saturating_sub(start)) {
                    continue;
                }
                body.seek(SeekFrom::Start(start))?;
                let mut data = vec![0; (end - start) as usize];
                body.read_exact(&mut data)?;
                if blake3::hash(&data).to_hex().as_str() == hash {
                    put(db, hash, &data)?;
                    repaired.insert(hash.clone());
                }
            }
            wanted.retain(|hash, _| !repaired.contains(hash));
        }
    }
    // Replay previous boundaries without rewriting retained manifests.
    for profile in 0..4 {
        if wanted.is_empty() {
            break;
        }
        body.rewind()?;
        let stream = match profile {
            0 => crate::chunking::stream(&mut *body, size, false),
            1 => crate::chunking::stream(&mut *body, size, true),
            2 if (131_073..=1_048_576).contains(&size) => {
                fastcdc::v2020::StreamCDC::new(&mut *body, 40 * 1024, 64 * 1024, 128 * 1024)
            }
            2 => continue,
            _ if (131_073..=8_388_608).contains(&size) => {
                let (min, avg) = if size <= 1_048_576 {
                    (24, 96)
                } else {
                    (32, 128)
                };
                fastcdc::v2020::StreamCDC::new(&mut *body, min * 1024, avg * 1024, 256 * 1024)
            }
            _ => break,
        };
        for part in stream {
            let data = part?.data;
            let hash = blake3::hash(&data).to_string();
            if wanted.remove(&hash).is_some() {
                put(db, &hash, &data)?;
                repaired.insert(hash);
                if wanted.is_empty() {
                    break;
                }
            }
        }
    }
    ensure!(
        wanted.is_empty(),
        "无法从已验证正文重建 {} 个块",
        wanted.len()
    );
    read_version(db, version, std::io::sink())
}

// 仅使用当前共享路径，禁止通过网络按块哈希探测另一设备的私人历史。
pub(crate) async fn repair_remote(
    receiver: &crate::Receiver,
    directory: &Path,
) -> Result<RepairReport> {
    let initial = audit(directory)?;
    let mut issues = Vec::new();
    let mut db = open(&receiver.state)?;
    let mut catalog = crate::catalog::Catalog::open(&receiver.state)?;
    let mut paths = BTreeMap::new();
    {
        let mut stmt = db.prepare(
            "SELECT v.path,v.hash,v.id,min(p.seq) FROM versions v JOIN parts p ON p.version=v.id
             WHERE v.current=1 AND p.hash=?1 GROUP BY v.id",
        )?;
        for item in &initial {
            let mut rows = stmt.query([&item.hash])?;
            while let Some(row) = rows.next()? {
                let path: String = row.get(0)?;
                let expected: String = row.get(1)?;
                let version: i64 = row.get(2)?;
                paths
                    .entry((path, expected, version))
                    .or_insert_with(BTreeMap::new)
                    .insert(item.hash.clone(), usize::try_from(row.get::<_, i64>(3)?)?);
            }
        }
    }
    let mut repaired = BTreeSet::new();
    for ((path, expected, version), mut wanted) in paths {
        wanted.retain(|hash, _| !repaired.contains(hash));
        if wanted.is_empty() {
            continue;
        }
        let result = async {
            let (peer, entry) = catalog.lookup(&path)?;
            ensure!(entry.hash == expected, "索引已更新");
            let (mut body, _) = receiver.fetch_body(&mut catalog, peer, &entry).await?;
            repair_body(
                &mut db,
                body.as_file_mut(),
                version,
                entry.size,
                &mut wanted,
                &mut repaired,
            )
        }
        .await;
        if let Err(error) = result {
            issues.push(format!("{path}：{error}"));
        }
    }
    finish(directory, &initial, issues)
}

#[test]
fn repair_pre_split_medium_manifest_without_range_index() -> Result<()> {
    use std::io::Write;
    let temp = tempfile::tempdir()?;
    let mut db = open(temp.path())?;
    let mut bytes = vec![0; 600 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut bytes);
    let hash = blake3::hash(&bytes).to_string();
    let mut body = tempfile::tempfile()?;
    body.write_all(&bytes)?;
    db.execute(
        "INSERT INTO versions(path,hash,size,recorded,current) VALUES('old',?1,?2,1,0)",
        params![hash, bytes.len() as i64],
    )?;
    let version = db.last_insert_rowid();
    let mut wanted = BTreeMap::new();
    let chunks = fastcdc::v2020::StreamCDC::new(&bytes[..], 40 * 1024, 64 * 1024, 128 * 1024);
    for (seq, part) in chunks.enumerate() {
        let data = part?.data;
        let key = blake3::hash(&data).to_string();
        db.execute(
            "INSERT INTO blocks VALUES(?1,?2)",
            params![key, data.len() as i64],
        )?;
        db.execute(
            "INSERT INTO parts VALUES(?1,?2,?3)",
            params![version, seq as i64, key],
        )?;
        wanted.insert(key, data.len());
    }
    let count = wanted.len();
    let mut repaired = BTreeSet::new();
    repair_body(
        &mut db,
        &mut body,
        version,
        bytes.len() as u64,
        &mut wanted,
        &mut repaired,
    )?;
    assert_eq!(repaired.len(), count);
    let mut actual = vec![];
    read_version(&db, version, &mut actual)?;
    assert_eq!(blake3::hash(&actual).to_string(), hash);
    Ok(())
}
