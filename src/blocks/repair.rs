//! 巡检使用只读连接。修复只允许覆盖仍有引用且哈希已核对的块。
use super::*;
use std::io::{Seek, SeekFrom};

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

// 仅使用当前共享路径，禁止通过网络按块哈希探测另一设备的私人历史。
pub(crate) async fn repair_remote(
    receiver: &crate::Receiver,
    directory: &Path,
) -> Result<RepairReport> {
    let initial = audit(directory)?;
    let mut issues = Vec::new();
    let mut db = open(&receiver.state)?;
    let mut catalog = crate::catalog::Catalog::open(&receiver.state)?;
    let mut paths = std::collections::BTreeSet::new();
    for item in &initial {
        let mut stmt=db.prepare("SELECT DISTINCT path,versions.hash FROM versions JOIN parts ON version=id WHERE current=1 AND parts.hash=?1")?;
        for row in stmt.query_map([&item.hash], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            paths.insert(row?);
        }
    }
    for (path, expected) in paths {
        let result=async{
            let (peer,entry)=catalog.lookup(&path)?;
            ensure!(entry.hash==expected,"索引已更新");
            let (mut body,_)=receiver.fetch_body(&mut catalog,peer,&entry).await?;
            let mut offset=0;
            let parts=db.prepare("SELECT hash,size FROM parts JOIN blocks USING(hash) WHERE version=(SELECT id FROM versions WHERE current=1 AND path=?1 AND hash=?2) ORDER BY seq")?.query_map(params![path,expected],|r|Ok((r.get::<_,String>(0)?,r.get::<_,u32>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for (hash,len) in parts{
                ensure!((1..=262144).contains(&len),"块长度异常");
                if initial.iter().any(|d|d.hash==hash) && BlockStore::read(&db,&hash,len).is_err(){
                    let mut data=vec![0;len as usize];
                    body.seek(SeekFrom::Start(offset))?;
                    body.read_exact(&mut data)?;
                    put(&mut db,&hash,&data)?;
                }
                offset+=u64::from(len);
            }
            Ok::<_,anyhow::Error>(())
        }.await;
        if let Err(error) = result {
            issues.push(format!("{path}：{error}"));
        }
    }
    finish(directory, &initial, issues)
}
