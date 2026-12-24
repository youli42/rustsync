//! v1 采用封口后不可变的容器。先持久化文件，后提交索引。回滚或断电留下的容器由暂存标记回收。
use super::*;
use std::{
    collections::BTreeSet,
    fs,
    io::{Seek, SeekFrom},
    path::PathBuf,
};

const DIR: &str = "block-packs-v1";
const MAGIC: &[u8; 8] = b"RS3PACK1";
const LIMIT: u64 = 8 * 1024 * 1024;

pub(super) fn valid_name(name: &str) -> bool {
    name.strip_prefix("pack-").is_some_and(|suffix| {
        suffix.len() == 16 && suffix.bytes().all(|c| c.is_ascii_alphanumeric())
    })
}

fn root(db: &Connection) -> Result<PathBuf> {
    let path = plain::state(db)?.join(DIR);
    ensure!(
        path.symlink_metadata()?.is_dir() && path.canonicalize()? == path,
        "分块容器目录异常"
    );
    Ok(path)
}

pub(super) fn present(db: &Connection, hash: &str) -> Result<bool> {
    if !db.table_exists(None, "pack_index")? {
        return Ok(false);
    }
    Ok(db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM pack_index WHERE hash=?1)")?
        .query_row([hash], |r| r.get(0))?)
}

pub(super) fn read(db: &Connection, hash: &str, size: u32) -> Result<Option<Vec<u8>>> {
    if !db.table_exists(None, "pack_index")? {
        return Ok(None);
    }
    let loc: Option<(String, u32, u32)> = db
        .prepare_cached("SELECT name,offset,size FROM pack_index WHERE hash=?1")?
        .query_row([hash], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()?;
    let Some((name, offset, len)) = loc else {
        return Ok(None);
    };
    ensure!(
        valid_name(&name)
            && size == len
            && (1..=262144).contains(&size)
            && offset >= 8
            && u64::from(offset) <= LIMIT + 8 - u64::from(size),
        "块索引异常"
    );
    let path = root(db)?.join(name);
    ensure!(
        path.symlink_metadata()?.is_file() && path.canonicalize()? == path,
        "分块容器路径异常"
    );
    let mut file = File::open(path)?;
    let mut magic = [0; 8];
    file.read_exact(&mut magic)?;
    ensure!(&magic == MAGIC, "分块容器版本错误");
    file.seek(SeekFrom::Start(u64::from(offset)))?;
    let mut bytes = vec![0; size as usize];
    file.read_exact(&mut bytes)?;
    ensure!(
        blake3::hash(&bytes).to_hex().as_str() == hash,
        "容器内数据块校验失败"
    );
    Ok(Some(bytes))
}

pub(crate) fn publish(db: &Connection, blocks: &[(&str, &[u8])]) -> Result<()> {
    ensure!(!db.is_autocommit(), "容器发布需要事务");
    if blocks.is_empty() {
        return Ok(());
    }
    let state = plain::state(db)?;
    let dir = plain::checked_dir(&state, DIR)?;
    let staging = plain::checked_dir(&state, "block-staging")?;
    files::sync_dir(&state)?;
    let (marker, path) = tempfile::Builder::new()
        .prefix("pack-")
        .rand_bytes(16)
        .tempfile_in(&staging)?
        .keep()?;
    let name = path.file_name().unwrap().to_str().unwrap();
    ensure!(valid_name(name), "无效的容器名");
    marker.sync_all()?;
    files::sync_dir(&staging)?;
    let mut file = File::create_new(dir.join(name))?;
    file.write_all(MAGIC)?;
    let mut length = 0u64;
    let mut seen = BTreeSet::new();
    for &(hash, data) in blocks {
        ensure!(
            seen.insert(hash)
                && (1..=262144).contains(&data.len())
                && blake3::hash(data).to_hex().as_str() == hash,
            "无效或重复的数据块"
        );
        length += data.len() as u64;
        ensure!(length <= LIMIT, "分块容器超限");
        file.write_all(data)?;
    }
    file.sync_all()?;
    files::sync_dir(&dir)?;
    db.execute(
        "INSERT INTO pack_files(name,bytes) VALUES(?1,?2)",
        params![name, i64::try_from(length)?],
    )?;
    let mut offset = 8u64;
    let mut stmt=db.prepare_cached("INSERT INTO pack_index(hash,name,offset,size) VALUES(?1,?2,?3,?4) ON CONFLICT(hash) DO UPDATE SET name=excluded.name,offset=excluded.offset,size=excluded.size")?;
    for &(hash, data) in blocks {
        stmt.execute(params![
            hash,
            name,
            i64::try_from(offset)?,
            data.len() as u32
        ])?;
        offset += data.len() as u64;
    }
    // 与独立块发布一致，提交之前从磁盘重读确认，避免索引指向损坏数据。
    drop(file);
    for &(hash, data) in blocks {
        ensure!(
            read(db, hash, data.len() as u32)?.is_some(),
            "找不到刚写入的块"
        );
    }
    Ok(())
}

pub(super) fn recover(db: &Connection, name: &str) -> Result<()> {
    ensure!(!db.is_autocommit() && valid_name(name), "容器回收状态异常");
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pack_index WHERE name=?1)",
        [name],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    let path = root(db)?.join(name);
    if path.try_exists()? {
        ensure!(
            path.symlink_metadata()?.is_file() && path.canonicalize()? == path,
            "无效的容器路径"
        );
        fs::remove_file(path)?;
    }
    db.execute("DELETE FROM pack_files WHERE name=?1", [name])?;
    Ok(())
}

// 每次只整理一个容器。替换事务提交后才允许在新事务中解除旧文件链接。
pub(crate) fn compact(db: &mut Connection) -> Result<bool> {
    let name: Option<String> = db
        .query_row(
            "SELECT name FROM pack_files WHERE 2*live<=bytes ORDER BY live LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(name) = name else { return Ok(false) };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut items = Vec::new();
    let mut total = 0u64;
    {
        let mut stmt =
            tx.prepare("SELECT hash,size FROM pack_index WHERE name=?1 ORDER BY offset")?;
        for row in stmt.query_map([&name], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
        })? {
            let (hash, size) = row?;
            total += u64::from(size);
            ensure!(total <= LIMIT, "容器索引超限");
            let data = read(&tx, &hash, size)?.context("找不到待整理块")?;
            items.push((hash, data));
        }
    }
    publish(
        &tx,
        &items
            .iter()
            .map(|(h, b)| (h.as_str(), b.as_slice()))
            .collect::<Vec<_>>(),
    )?;
    tx.commit()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    recover(&tx, &name)?;
    tx.commit()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn format_upgrade_is_atomic_and_rejects_unknown_versions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("blocks.sqlite3");
        let db = Connection::open(&file)?;
        db.execute_batch(
            "CREATE TABLE blocks(hash TEXT PRIMARY KEY, size INTEGER NOT NULL);
                          INSERT INTO blocks VALUES ('legacy', 3);
                          CREATE TABLE pack_index(broken INTEGER);",
        )?;
        assert!(open(root.path()).is_err());
        assert!(!db.table_exists(None, "pack_files")?);
        assert_eq!(check_format(&db)?, 0);
        db.execute_batch("DROP TABLE pack_index")?;
        let upgraded = open(root.path())?;
        assert_eq!(check_format(&upgraded)?, BLOCK_FORMAT);
        assert_eq!(
            upgraded.query_row("SELECT size FROM blocks WHERE hash='legacy'", [], |r| r
                .get::<_, i64>(0))?,
            3
        );
        drop(upgraded);
        db.pragma_update(None, "user_version", BLOCK_FORMAT + 1)?;
        assert!(open(root.path()).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "容器物理文件数、批量持久化和随机读取对照"]
    fn compare_pack() -> Result<()> {
        let samples = (0..512u32)
            .map(|i| {
                let mut data = vec![0; 16 * 1024];
                blake3::Hasher::new()
                    .update(&i.to_le_bytes())
                    .finalize_xof()
                    .fill(&mut data);
                (blake3::hash(&data).to_string(), data)
            })
            .collect::<Vec<_>>();
        for packs in [false, true] {
            let temp = tempfile::tempdir()?;
            let mut db = open(temp.path())?;
            let start = std::time::Instant::now();
            for batch in samples.chunks(32) {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                if packs {
                    publish(
                        &tx,
                        &batch
                            .iter()
                            .map(|(h, d)| (h.as_str(), d.as_slice()))
                            .collect::<Vec<_>>(),
                    )?;
                } else {
                    let mut loose = BlockStore::default();
                    for (h, d) in batch {
                        loose.publish(&tx, h, d)?;
                    }
                }
                for (h, d) in batch {
                    tx.execute(
                        "INSERT INTO blocks VALUES(?1,?2)",
                        params![h, d.len() as u32],
                    )?;
                }
                tx.commit()?;
            }
            files::cleanup(&db)?;
            let write = start.elapsed();
            let mut latencies = Vec::new();
            for i in 0..1024 {
                let (h, d) = &samples[(i * 151) % 512];
                let read = std::time::Instant::now();
                assert_eq!(BlockStore::read(&db, h, d.len() as u32)?, *d);
                latencies.push(read.elapsed().as_micros());
            }
            latencies.sort_unstable();
            let count = if packs {
                fs::read_dir(temp.path().join(DIR))?.count()
            } else {
                fs::read_dir(temp.path().join("blocks"))?
                    .map(|dir| fs::read_dir(dir.unwrap().path()).unwrap().count())
                    .sum()
            };
            assert_eq!(count, if packs { 16 } else { 512 });
            eprintln!(
                "packs={packs} files={count} write={write:?} random_p50_us={} random_p95_us={}",
                latencies[512], latencies[972]
            );
        }
        Ok(())
    }

    #[test]
    fn recovery_and_compaction_preserve_shared_blocks() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = open(root.path())?;
        let a = blake3::hash(b"abc").to_string();
        let b = blake3::hash(b"def").to_string();
        {
            let tx = db.transaction()?;
            publish(&tx, &[(&a, b"abc"), (&b, b"def")])?;
        }
        drop(db);
        let mut db = open(root.path())?;
        assert_eq!(fs::read_dir(root.path().join(DIR))?.count(), 0);
        let tx = db.transaction()?;
        publish(&tx, &[(&a, b"abc"), (&b, b"def")])?;
        tx.execute("INSERT INTO blocks VALUES(?1,3)", [&a])?;
        tx.execute(
            "INSERT INTO incoming(target,hash,size) VALUES(?1,?1,3)",
            [&b],
        )?;
        tx.commit()?;
        let before: String =
            db.query_row("SELECT name FROM pack_index WHERE hash=?1", [&b], |row| {
                row.get(0)
            })?;
        db.execute("DELETE FROM blocks", [])?;
        files::cleanup(&db)?;
        assert!(compact(&mut db)?);
        assert!(!root.path().join(DIR).join(before).exists());
        assert_eq!(BlockStore::read(&db, &b, 3)?, b"def");
        assert!(BlockStore::read(&db, &a, 3).is_err());
        db.execute("DELETE FROM incoming", [])?;
        files::cleanup(&db)?;
        assert!(compact(&mut db)?);
        assert_eq!(fs::read_dir(root.path().join(DIR))?.count(), 0);
        Ok(())
    }
    #[test]
    fn compact_and_repair_preserve_history_snapshot_trash_and_current() -> Result<()> {
        use crate::{network::parts::Part, snapshots};
        let root = tempfile::tempdir()?;
        let directory = root.path();
        let state = folder::metadata_directory(directory)?;
        let cat = catalog::Catalog::open(&state)?;
        let mut db = open(&state)?;
        let old = blake3::hash(b"old").to_string();
        let current = blake3::hash(b"now").to_string();
        let unused = blake3::hash(&[0; 32]).to_string();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        BlockStore::publish_batch(
            &tx,
            &[(&old, b"old"), (&current, b"now"), (&unused, &[0; 32])],
        )?;
        for (hash, size) in [(&old, 3), (&current, 3), (&unused, 32)] {
            tx.execute(
                "INSERT INTO incoming(target,hash,size) VALUES(?1,?1,?2)",
                params![hash, size],
            )?;
        }
        tx.commit()?;
        let mut record = |hash: &str| -> Result<()> {
            let file: FileEntry =
                serde_json::from_value(serde_json::json!({"path":"doc","size":3,"hash":hash}))?;
            record_manifest(
                &mut db,
                &file,
                &vec![Part {
                    hash: hash.to_string(),
                    len: 3,
                }],
                3,
            )?;
            cat.mark_materialized(&file)?;
            Ok(())
        };
        record(&old)?;
        let snapshot = snapshots::packed_snapshot(&state, None)?;
        let trash = snapshots::packed_snapshot(&state, Some(("doc", &old)))?;
        record(&current)?;
        db.execute("DELETE FROM incoming WHERE target=?1", [&unused])?;
        files::cleanup(&db)?;
        assert!(BlockStore::compact(&mut db)?);
        assert!(audit(directory)?.is_empty());
        let (name, offset): (String, u32) = db.query_row(
            "SELECT name,offset FROM pack_index WHERE hash=?1",
            [&old],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .open(state.join(DIR).join(name))?;
            file.seek(SeekFrom::Start(u64::from(offset)))?;
            file.write_all(b"bad")?;
        }
        let damage = audit(directory)?;
        assert_eq!(damage.len(), 1);
        let issue = &damage[0];
        assert_eq!(
            (issue.current, issue.history, issue.snapshots, issue.trash),
            (0, 1, 1, 1)
        );
        let source = tempfile::tempdir()?;
        fs::write(source.path().join("doc"), b"old")?;
        snapshots::create(source.path())?;
        assert_eq!(repair_from(directory, source.path())?.repaired, 1);
        assert_eq!(BlockStore::read(&db, &current, 3)?, b"now");
        let id = db.query_row("SELECT id FROM versions WHERE current=0", [], |r| r.get(0))?;
        for target in [
            recover_copy(directory, id)?,
            snapshots::recover(directory, snapshot)?,
            snapshots::recover(directory, trash)?,
        ] {
            assert_eq!(fs::read(directory.join(target).join("doc"))?, b"old");
        }
        assert_eq!(verify(directory)?.damaged, 0);
        Ok(())
    }
}
