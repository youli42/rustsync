//! File bodies are published before committing their manifests.
pub(crate) mod files;
pub(crate) mod online;
mod pack;
pub(crate) use files::BlockStore;
mod plain;
mod repair;
mod review;
use crate::{
    StorageOptions,
    catalog::{self, FileEntry},
    folder, storage,
};
use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
pub(crate) use repair::repair_remote;
pub use repair::{Damage, RepairReport, audit, repair_from};

pub(crate) use plain::{convert_history, copy_checked, recover_plain};
pub use review::{Document, document, export_version, timeline};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
    time::Duration,
};

#[derive(Serialize, Debug)]
pub struct Version {
    pub id: i64,
    pub path: String,
    pub hash: String,
    pub size: i64,
    pub recorded_ms: i64,
    pub current: bool,
}

#[derive(Serialize)]
pub struct BlockStats {
    pub blocks: i64,
    pub stored_bytes: i64,
    pub logical_bytes: i64,
    pub history_count: i64,
    pub next_before: Option<i64>,
    pub versions: Vec<Version>,
}

const BLOCK_FORMAT: i64 = 1;

fn check_format(db: &Connection) -> Result<i64> {
    let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        matches!(version, 0 | BLOCK_FORMAT),
        "不支持的分块库版本 {version}"
    );
    ensure!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('blocks') WHERE name='data')",
            [],
            |r| r.get::<_, bool>(0)
        )?,
        "不支持旧版分块库，请使用原版本导出数据后新建仓库"
    );
    Ok(version)
}

pub(crate) fn open(state: &Path) -> Result<Connection> {
    let file = state.join("blocks.sqlite3");
    if let Ok(m) = file.symlink_metadata() {
        ensure!(m.is_file(), "invalid block database");
    }
    let db = Connection::open(file)?;
    db.busy_timeout(Duration::from_secs(10))?;
    db.execute_batch("PRAGMA foreign_keys=ON;")?;
    // 旧库未标注版本。建表和版本号一起提交，失败时保留原始结构。
    {
        let migration = if check_format(&db)? == 0 {
            let tx = rusqlite::Transaction::new_unchecked(&db, TransactionBehavior::Immediate)?;
            check_format(&tx)?;
            Some(tx)
        } else {
            None
        };
        db.execute_batch("CREATE TABLE IF NOT EXISTS blocks(hash TEXT PRIMARY KEY, size INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS pack_files(name TEXT PRIMARY KEY,bytes INTEGER NOT NULL CHECK(bytes BETWEEN 1 AND 8388608),live INTEGER NOT NULL DEFAULT 0 CHECK(live>=0));
        CREATE TABLE IF NOT EXISTS pack_index(hash TEXT PRIMARY KEY,name TEXT NOT NULL REFERENCES pack_files,offset INTEGER NOT NULL CHECK(offset>=8),size INTEGER NOT NULL CHECK(size BETWEEN 1 AND 262144));
        CREATE INDEX IF NOT EXISTS by_pack ON pack_index(name,offset);
        CREATE TRIGGER IF NOT EXISTS pack_add AFTER INSERT ON pack_index BEGIN
            UPDATE pack_files SET live=live+NEW.size WHERE name=NEW.name; END;
        CREATE TRIGGER IF NOT EXISTS pack_move AFTER UPDATE ON pack_index BEGIN
            UPDATE pack_files SET live=live-OLD.size WHERE name=OLD.name;
            UPDATE pack_files SET live=live+NEW.size WHERE name=NEW.name; END;
        CREATE TRIGGER IF NOT EXISTS pack_drop AFTER DELETE ON pack_index BEGIN
            UPDATE pack_files SET live=live-OLD.size WHERE name=OLD.name; END;
        CREATE TABLE IF NOT EXISTS incoming(target TEXT,hash TEXT,size INTEGER NOT NULL,updated INTEGER DEFAULT(unixepoch()),PRIMARY KEY(target,hash));
        CREATE TABLE IF NOT EXISTS adaptive_targets(target TEXT PRIMARY KEY,started INTEGER DEFAULT(unixepoch()));
        CREATE INDEX IF NOT EXISTS incoming_hash ON incoming(hash);
        CREATE TABLE IF NOT EXISTS expired_blocks(hash TEXT PRIMARY KEY);
        CREATE TRIGGER IF NOT EXISTS retire_block AFTER DELETE ON blocks BEGIN
            INSERT OR IGNORE INTO expired_blocks VALUES(OLD.hash);
        END;
        CREATE TRIGGER IF NOT EXISTS retire_incoming AFTER DELETE ON incoming BEGIN
            INSERT OR IGNORE INTO expired_blocks VALUES(OLD.hash);
        END;
        CREATE TABLE IF NOT EXISTS versions(
            id INTEGER PRIMARY KEY AUTOINCREMENT,path TEXT NOT NULL, hash TEXT NOT NULL,
            size INTEGER NOT NULL, recorded INTEGER NOT NULL, current INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS head_token(id INTEGER PRIMARY KEY, serial BLOB NOT NULL);
        CREATE TRIGGER IF NOT EXISTS head_add AFTER INSERT ON versions WHEN NEW.current=1 BEGIN
            INSERT OR REPLACE INTO head_token VALUES(1,randomblob(16)); END;
        CREATE TRIGGER IF NOT EXISTS head_change AFTER UPDATE ON versions WHEN OLD.current=1 OR NEW.current=1 BEGIN
            INSERT OR REPLACE INTO head_token VALUES(1,randomblob(16)); END;
        CREATE TRIGGER IF NOT EXISTS head_remove AFTER DELETE ON versions WHEN OLD.current=1 BEGIN
            INSERT OR REPLACE INTO head_token VALUES(1,randomblob(16)); END;
        CREATE UNIQUE INDEX IF NOT EXISTS head ON versions(path) WHERE current=1;
        CREATE INDEX IF NOT EXISTS by_path ON versions(path,id);
        CREATE INDEX IF NOT EXISTS retired_hash ON versions(hash) WHERE current=0;
        CREATE INDEX IF NOT EXISTS live_hash ON versions(hash) WHERE current=1;
        CREATE TABLE IF NOT EXISTS online_family(
            path TEXT PRIMARY KEY, identity BLOB NOT NULL, family INTEGER NOT NULL,
            pending INTEGER, hash TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS version_family(
            version INTEGER PRIMARY KEY REFERENCES versions ON DELETE CASCADE,
            family INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS by_family ON version_family(family,version);
        CREATE TABLE IF NOT EXISTS history_since(
            version INTEGER PRIMARY KEY REFERENCES versions ON DELETE CASCADE,
            retired_ms INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS by_retirement ON history_since(retired_ms);
        CREATE TRIGGER IF NOT EXISTS mark_history AFTER UPDATE OF current ON versions
            WHEN OLD.current=1 AND NEW.current=0
            BEGIN
                INSERT INTO history_since VALUES(NEW.id, CAST(unixepoch('subsec')*1000 AS INTEGER));
            END;
        CREATE TABLE IF NOT EXISTS parts(
            version INTEGER REFERENCES versions ON DELETE CASCADE, seq INTEGER,
            hash TEXT REFERENCES blocks, PRIMARY KEY(version,seq));
        CREATE TABLE IF NOT EXISTS plain_versions(
            version INTEGER PRIMARY KEY REFERENCES versions ON DELETE CASCADE, name TEXT UNIQUE);
        CREATE TABLE IF NOT EXISTS expired_plain(name TEXT PRIMARY KEY, hash TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS queue_plain BEFORE DELETE ON versions BEGIN
            INSERT OR IGNORE INTO expired_plain SELECT name,OLD.hash FROM plain_versions
                WHERE version=OLD.id AND name IS NOT NULL;
        END;
        CREATE TABLE IF NOT EXISTS range_index(
            version INTEGER PRIMARY KEY REFERENCES versions ON DELETE CASCADE,
            starts BLOB NOT NULL, plan BLOB NOT NULL);
        CREATE INDEX IF NOT EXISTS by_hash ON parts(hash);")?;
        db.execute_batch(include_str!("snapshots.sql"))?;
        if let Some(tx) = migration {
            tx.pragma_update(None, "user_version", BLOCK_FORMAT)?;
            tx.commit()?;
        }
    }
    files::cleanup(&db)?;
    Ok(db)
}

pub(crate) fn gc(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM objects WHERE NOT EXISTS (SELECT 1 FROM snapshot_entries WHERE object=objects.hash)", [])?;
    db.execute(
        "DELETE FROM blocks WHERE NOT EXISTS (SELECT 1 FROM parts WHERE parts.hash=blocks.hash) AND NOT EXISTS (SELECT 1 FROM object_parts WHERE chunk=blocks.hash)",
        [],
    )?;
    Ok(())
}

pub(crate) fn needed_by_plain_history(db: &Connection, hash: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM versions JOIN plain_versions ON version=id
         WHERE current=0 AND name IS NULL AND hash=?1)",
        [hash],
        |row| row.get(0),
    )?)
}

fn expire(db: &Connection, days: u32) -> Result<bool> {
    if days == 0 {
        return Ok(false);
    }
    let cutoff = storage::now().saturating_sub(u64::from(days) * 86_400_000);
    Ok(db.execute(
        "DELETE FROM versions WHERE current=0 AND id IN
         (SELECT version FROM history_since WHERE retired_ms <= ?1)",
        [i64::try_from(cutoff)?],
    )? > 0)
}

pub(crate) fn apply_retention(state: &Path, options: StorageOptions) -> Result<()> {
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(());
    }
    let mut db = open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // The old schema only recorded when content was first seen. Give existing
    // history a full retention window instead of expiring it retroactively.
    tx.execute(
        "INSERT OR IGNORE INTO history_since
        SELECT id, ?1 FROM versions WHERE current=0",
        [i64::try_from(storage::now())?],
    )?;
    let removed = tx.execute("DELETE FROM versions WHERE id IN (
        SELECT id FROM (SELECT id, row_number() OVER (PARTITION BY path ORDER BY id DESC) AS position
            FROM versions WHERE current=0) WHERE position > ?1)", [options.history_limit])?;
    if expire(&tx, options.history_days)? || removed != 0 {
        gc(&tx)?;
    }
    tx.commit()?;
    plain::cleanup(&db)
}

pub(crate) fn record(
    db: &mut Connection,
    entry: &FileEntry,
    source: File,
    limit: u32,
) -> Result<()> {
    save_head(db, entry, Some(source), limit)
}

pub(crate) fn save_head(
    db: &mut Connection,
    entry: &FileEntry,
    source: Option<File>,
    limit: u32,
) -> Result<()> {
    save_source(db, entry, source.map(HeadSource::File), limit)
}

enum HeadSource<'a> {
    File(File),
    Manifest(&'a crate::network::parts::Plan),
}

pub(crate) fn record_manifest(
    db: &mut Connection,
    entry: &FileEntry,
    plan: &crate::network::parts::Plan,
    limit: u32,
) -> Result<()> {
    save_source(db, entry, Some(HeadSource::Manifest(plan)), limit)
}

fn save_source(
    db: &mut Connection,
    entry: &FileEntry,
    source: Option<HeadSource<'_>>,
    limit: u32,
) -> Result<()> {
    entry.validate()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let detached = online::family(&tx, &entry.path)?;
    let previous = tx
        .query_row(
            "SELECT id, hash, family FROM versions LEFT JOIN version_family ON version=id
         WHERE current=1 AND path=?1",
            [&entry.path],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .optional()?;
    if let Some((id, hash, _)) = &previous
        && hash == &entry.hash
    {
        let plain = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM plain_versions WHERE version=?1)",
            [id],
            |r| r.get::<_, bool>(0),
        )?;
        if plain == source.is_none() {
            if !plain && read_version(&tx, *id, std::io::sink()).is_err() {
                // An intact source can repair a failed verification on retry.
                tx.execute("DELETE FROM parts WHERE version=?1", [id])?;
                tx.execute("DELETE FROM range_index WHERE version=?1", [id])?;
                store_parts(&tx, *id, source.context("缺少修复来源")?, entry)?;
                read_version(&tx, *id, std::io::sink())?;
                tx.commit()?;
            } else if !plain {
                sync_version(&tx, *id)?;
            }
            return Ok(());
        }
        if let Some(file) = source {
            store_parts(&tx, *id, file, entry)?;
            tx.execute("DELETE FROM plain_versions WHERE version=?1", [id])?;
        } else {
            tx.execute("INSERT INTO plain_versions(version) VALUES(?1)", [id])?;
            read_version(&tx, *id, std::io::sink())?;
            tx.execute("DELETE FROM range_index WHERE version=?1", [id])?;
            tx.execute("DELETE FROM parts WHERE version=?1", [id])?;
        }
        tx.commit()?;
        return Ok(());
    }
    tx.execute("DELETE FROM online_family WHERE path=?1", [&entry.path])?;
    plain::archive(&tx, &entry.path)?;
    // An observed replacement inherits the current file's identity. Old databases
    // lack deletion boundaries, so only adopt the last live version, never infer
    // ancestry from matching names or matching content.
    let family = if let Some((head, _, family)) = previous {
        if family.is_none() {
            tx.execute("INSERT INTO version_family VALUES(?1,?1)", [head])?;
        }
        Some(family.unwrap_or(head))
    } else {
        None
    };
    tx.execute(
        "UPDATE versions SET current=0 WHERE path=?1 AND current=1",
        [&entry.path],
    )?;
    tx.execute(
        "INSERT INTO versions(path,hash,size,recorded,current) VALUES(?1,?2,?3,?4,1)",
        params![
            entry.path,
            entry.hash,
            i64::try_from(entry.size)?,
            i64::try_from(storage::now())?
        ],
    )?;
    let id = tx.last_insert_rowid();
    // The family number survives expiry of its first version (AUTOINCREMENT).
    tx.execute(
        "INSERT INTO version_family VALUES(?1,?2)",
        [id, family.or(detached).unwrap_or(id)],
    )?;
    if let Some(source) = source {
        store_parts(&tx, id, source, entry)?;
    } else {
        tx.execute("INSERT INTO plain_versions(version) VALUES(?1)", [id])?;
        read_version(&tx, id, std::io::sink())?;
    }
    if prune(&tx, &entry.path, limit)? {
        gc(&tx)?;
    }
    tx.commit()?;
    plain::cleanup(db)
}

fn store_parts(tx: &Connection, id: i64, source: HeadSource<'_>, entry: &FileEntry) -> Result<()> {
    let mut index =
        crate::network::parts::supported(entry).then(crate::network::ranges::BlockIndex::default);
    let mut link = |seq: i64, hash: &str, data: &[u8]| -> Result<()> {
        if let Some(index) = index.as_mut() {
            index.push(data);
        }
        tx.prepare_cached("INSERT INTO parts VALUES(?1,?2,?3)")?
            .execute(params![id, seq, hash])?;
        Ok(())
    };
    match source {
        HeadSource::File(file) => import(tx, file, entry.size, &entry.hash, link)?,
        HeadSource::Manifest(plan) => {
            let mut hash = blake3::Hasher::new();
            let mut size = 0;
            for (seq, part) in plan.iter().enumerate() {
                let data = BlockStore::read(tx, &part.hash, part.len.try_into()?)?;
                size += data.len() as u64;
                hash.update(&data);
                tx.prepare_cached("INSERT INTO blocks VALUES(?1,?2) ON CONFLICT(hash) DO UPDATE SET size=excluded.size WHERE blocks.size<>excluded.size")?.execute(params![part.hash,data.len() as i64])?;
                link(seq.try_into()?, &part.hash, &data)?;
            }
            ensure!(
                size == entry.size && hash.finalize().to_hex().as_str() == entry.hash,
                "分块清单与文件摘要不匹配"
            );
            sync_version(tx, id)?;
            tx.execute("DELETE FROM incoming WHERE target=?1", [&entry.hash])?;
        }
    }
    if let Some(index) = index {
        index.store(tx, id, entry)?;
    }
    Ok(())
}

pub(crate) fn import(
    tx: &Connection,
    source: File,
    expected_size: u64,
    expected_hash: &str,
    mut link: impl FnMut(i64, &str, &[u8]) -> Result<()>,
) -> Result<()> {
    let mut hasher = blake3::Hasher::new();
    let mut size = 0u64;
    let mut batch = BlockStore::default();
    for (seq, part) in crate::chunking::stream(
        source.take(expected_size.saturating_add(1)),
        expected_size,
        false,
    )
    .enumerate()
    {
        let part = part?;
        size += part.data.len() as u64;
        hasher.update(&part.data);
        let hash = blake3::hash(&part.data).to_hex().to_string();
        batch.publish(tx, &hash, &part.data)?;
        tx.execute(
            "INSERT INTO blocks VALUES(?1,?2) ON CONFLICT(hash) DO UPDATE SET size=excluded.size WHERE blocks.size<>excluded.size",
            params![hash, part.data.len() as i64],
        )?;
        link(i64::try_from(seq)?, &hash, &part.data)?;
    }
    ensure!(
        size == expected_size && hasher.finalize().to_hex().as_str() == expected_hash,
        "file changed during block import"
    );
    Ok(())
}

pub(crate) fn capture_tree(
    state: &Path,
    root: &Dir,
    entries: &std::collections::BTreeMap<String, FileEntry>,
    options: StorageOptions,
) -> Result<()> {
    if !options.block_store {
        return Ok(());
    }
    capture(state, root, entries.values(), options)?;
    let mut db = open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut changed = expire(&tx, options.history_days)?;
    for path in tx
        .prepare("SELECT path FROM versions WHERE current=1")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
    {
        if !entries.contains_key(&path)
            && root
                .symlink_metadata(&path)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            tx.execute(
                "UPDATE versions SET current=0 WHERE path=?1 AND current=1",
                [&path],
            )?;
            changed |= prune(&tx, &path, options.history_limit)?;
        }
    }
    if changed {
        gc(&tx)?;
    }
    tx.commit()?;
    plain::cleanup(&db)
}

fn prune(db: &Connection, path: &str, limit: u32) -> Result<bool> {
    Ok(db.execute("DELETE FROM versions WHERE id IN (
            SELECT id FROM versions WHERE path=?1 AND current=0 ORDER BY id DESC LIMIT -1 OFFSET ?2)",
            params![path,limit])?>0)
}

pub(crate) fn capture<'a>(
    state: &Path,
    root: &Dir,
    entries: impl Iterator<Item = &'a FileEntry>,
    options: StorageOptions,
) -> Result<()> {
    if !options.block_store {
        return Ok(());
    }
    let mut db = open(state)?;
    let mut query = db.prepare("SELECT hash FROM versions WHERE path=?1 AND current=1")?;
    let mut missing = Vec::new();
    for file in entries {
        let current: Option<String> = query.query_row([&file.path], |r| r.get(0)).optional()?;
        if current.as_ref() != Some(&file.hash) {
            missing.push(file);
        }
    }
    drop(query);
    for entry in missing {
        if root
            .symlink_metadata(&entry.path)
            .is_ok_and(|meta| meta.is_file())
            && root.canonicalize(&entry.path)? == Path::new(&entry.path)
        {
            record(
                &mut db,
                entry,
                root.open(&entry.path)?.into_std(),
                options.history_limit,
            )?;
        }
    }
    Ok(())
}

/// Called only for a verified rename. Snapshots and deleted files
/// sharing a former name retain their original paths.
pub(crate) fn rename(state: &Path, source: &str, destination: &str) -> Result<()> {
    rename_many(state, [(source, destination)])
}

pub(crate) fn rename_many<'a>(
    state: &Path,
    moves: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<()> {
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(());
    }
    let mut db = open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (source, destination) in moves {
        move_family(&tx, source, destination)?;
    }
    tx.commit()?;
    plain::cleanup(&db)
}

fn move_family(tx: &Connection, source: &str, destination: &str) -> Result<()> {
    // Binary range over the trailing slash, without LIKE wildcards or case folding.
    let heads = tx
        .prepare(
            "SELECT path,id,family FROM versions LEFT JOIN version_family ON version=id
        WHERE current=1 AND (path=?1 OR (path>=?2 AND path<?3))",
        )?
        .query_map(
            params![source, format!("{source}/"), format!("{source}0")],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (path, head, family) in heads {
        let next = format!("{destination}{}", &path[source.len()..]);
        plain::archive(tx, &next)?;
        // The destination was vacant on disk. Retire any stale cached head,
        // so it can never be mistaken for an ancestor of the incoming file.
        tx.execute(
            "UPDATE versions SET current=0 WHERE current=1 AND path=?1",
            [&next],
        )?;
        tx.execute(
            "UPDATE versions SET path=?1 WHERE path=?2 AND
            (id=?3 OR id IN (SELECT version FROM version_family WHERE family=?4))",
            params![next, path, head, family],
        )?;
    }
    Ok(())
}

pub(crate) fn preserve_before_replace(state: &Path, path: &str, next: Option<&str>) -> Result<()> {
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(());
    }
    let mut db = open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM versions WHERE current=1 AND path=?1 AND hash=?2)",
        params![path, next],
        |r| r.get::<_, bool>(0),
    )? {
        plain::archive(&tx, path)?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn forget(state: &Path, path: &str, retain: Option<u32>) -> Result<()> {
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(());
    }
    let mut db = open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(limit) = retain {
        tx.execute("DELETE FROM online_family WHERE path=?1", [path])?;
        plain::archive(&tx, path)?;
        tx.execute(
            "UPDATE versions SET current=0 WHERE path=?1 AND current=1",
            [path],
        )?;
        if prune(&tx, path, limit)? {
            gc(&tx)?;
        }
    } else if tx.execute("DELETE FROM versions WHERE path=?1 AND current=1", [path])? > 0 {
        gc(&tx)?;
    }
    tx.commit()?;
    plain::cleanup(&db)
}

pub(crate) fn head_token(state: &Path) -> Result<Option<Vec<u8>>> {
    let path = state.join("blocks.sqlite3");
    if !path.is_file() {
        return Ok(None);
    }
    ensure!(path.symlink_metadata()?.is_file(), "分块库路径异常");
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    if !db.table_exists(None, "head_token")? {
        return Ok(None);
    }
    Ok(db
        .query_row("SELECT serial FROM head_token WHERE id=1", [], |row| {
            row.get(0)
        })
        .optional()?)
}

pub(crate) fn stored_subset(
    state: &Path,
    entries: &[FileEntry],
) -> Result<std::collections::BTreeSet<String>> {
    if entries.is_empty() {
        return Ok(Default::default());
    }
    let hashes: Vec<_> = entries.iter().map(|e| &e.hash).collect();
    let db = open(state)?;
    Ok(db.prepare("SELECT DISTINCT hash FROM versions WHERE current=1 AND hash IN(SELECT value FROM json_each(?1)) AND NOT EXISTS(SELECT 1 FROM plain_versions WHERE version=id)")?.query_map([serde_json::to_string(&hashes)?],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn cached_hashes(state: &Path) -> Result<std::collections::BTreeSet<String>> {
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(Default::default());
    }
    let db = open(state)?;
    let hashes = db
        .prepare("SELECT DISTINCT hash FROM versions WHERE current=1 AND id NOT IN (SELECT version FROM plain_versions)")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(hashes)
}

pub(crate) fn cached(state: &Path, entry: &FileEntry) -> Result<Option<tempfile::NamedTempFile>> {
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(None);
    }
    let mut db = open(state)?;
    let tx = db.transaction()?;
    let id: Option<i64> = tx
        .query_row(
            "SELECT id FROM versions WHERE current=1 AND hash=?1 AND size=?2 AND id NOT IN (SELECT version FROM plain_versions) LIMIT 1",
            params![entry.hash, i64::try_from(entry.size)?],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else { return Ok(None) };
    let dir = state.join("cache");
    std::fs::create_dir_all(&dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    read_version(&tx, id, temp.as_file_mut())?;
    std::io::Seek::rewind(temp.as_file_mut())?;
    Ok(Some(temp))
}

pub(crate) fn verify_packed_head(db: &Connection, entry: &FileEntry) -> Result<()> {
    let head = db
        .query_row(
            "SELECT id FROM versions WHERE path=?1 AND hash=?2 AND current=1
         AND id NOT IN(SELECT version FROM plain_versions)",
            rusqlite::params![entry.path, entry.hash],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .context("缺少分块版本")?;
    read_version(db, head, std::io::sink())?;
    sync_version(db, head)
}

fn sync_version(db: &Connection, id: i64) -> Result<()> {
    files::sync_manifest(db, "SELECT hash FROM parts WHERE version=?1", id)
}

pub(crate) fn read_version(db: &Connection, id: i64, out: impl Write) -> Result<()> {
    let (hash, size): (String, i64) =
        db.query_row("SELECT hash,size FROM versions WHERE id=?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let mut out = out;
    if plain::read(db, id, &hash, size as u64, &mut out)? {
        return Ok(());
    }
    let mut stmt = db.prepare(
        "SELECT hash,blocks.size,seq FROM parts LEFT JOIN blocks USING(hash) WHERE version=?1 ORDER BY seq",
    )?;
    read_parts(db, stmt.query([id])?, &hash, size, out)
}

pub(crate) fn read_parts(
    db: &Connection,
    mut parts: rusqlite::Rows<'_>,
    hash: &str,
    size: i64,
    mut out: impl Write,
) -> Result<()> {
    let mut written = 0;
    let mut hasher = blake3::Hasher::new();
    let mut seq = 0_i64;
    while let Some(row) = parts.next()? {
        ensure!(row.get::<_, i64>(2)? == seq, "分块清单序号不连续");
        seq += 1;
        let data = &BlockStore::read(db, &row.get::<_, String>(0)?, row.get(1)?)?;
        hasher.update(data);
        written += data.len() as u64;
        out.write_all(data)?;
    }
    ensure!(
        written == u64::try_from(size)? && hasher.finalize().to_hex().as_str() == hash,
        "文件完整性校验失败"
    );
    Ok(())
}

#[derive(Debug, Default, Serialize)]
pub struct IntegrityReport {
    pub blocks: i64,
    pub versions: usize,
    pub objects: usize,
    pub damaged: usize,
    pub orphan_blocks: i64,
    pub issues: Vec<String>,
}

/// Verify the local manifests and their bodies in a consistent read snapshot.
/// No repair, cleanup, working-file writes or network reads are performed.
pub fn verify(directory: &Path) -> Result<IntegrityReport> {
    let state = directory.canonicalize()?.join(".RustSync");
    let file = state.join("blocks.sqlite3");
    match file.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        metadata => ensure!(
            metadata?.is_file() && state.canonicalize()? == state,
            "分块库路径异常"
        ),
    }
    let mut db = Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(10))?;
    let tx = db.transaction()?;
    check_format(&tx)?;
    let check: String = tx.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    ensure!(check == "ok", "分块库结构异常，{check}");
    let dangling: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM parts LEFT JOIN versions ON version=id WHERE id IS NULL)",
        [],
        |r| r.get(0),
    )?;
    ensure!(!dangling, "分块清单引用了不存在的版本");
    let has_objects = tx.table_exists(None, "object_parts")?;
    let mut report = IntegrityReport {
        blocks: tx.query_row("SELECT count(*) FROM blocks", [], |r| r.get(0))?,
        orphan_blocks: tx.query_row(
            if has_objects {"SELECT count(*) FROM blocks WHERE NOT EXISTS
            (SELECT 1 FROM parts WHERE parts.hash=blocks.hash) AND NOT EXISTS
            (SELECT 1 FROM object_parts WHERE chunk=blocks.hash)"} else {"SELECT count(*) FROM blocks WHERE NOT EXISTS (SELECT 1 FROM parts WHERE parts.hash=blocks.hash)"},
            [],
            |r| r.get(0),
        )?,
        ..Default::default()
    };
    let mut versions = tx.prepare("SELECT id,path,current FROM versions ORDER BY id DESC")?;
    let mut rows = versions.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let path: String = row.get(1)?;
        let kind = if row.get::<_, bool>(2)? {
            "当前"
        } else {
            "历史"
        };
        report.versions += 1;
        if let Err(error) =
            catalog::validate_path(&path).and_then(|_| read_version(&tx, id, std::io::sink()))
        {
            report.damaged += 1;
            if report.issues.len() < 20 {
                report
                    .issues
                    .push(format!("{path}（{kind}版本 #{id}）{error}"));
            }
        }
    }
    if has_objects {
        crate::snapshots::verify(&tx, &mut report)?;
    }
    Ok(report)
}

pub fn inspect(directory: &Path) -> Result<BlockStats> {
    stats(directory, false, None)
}

/// An exclusive ID cursor keeps older pages stable as new versions arrive.
pub fn history_page(directory: &Path, before: Option<i64>) -> Result<BlockStats> {
    stats(directory, true, before)
}

fn stats(directory: &Path, history_only: bool, before: Option<i64>) -> Result<BlockStats> {
    let state = folder::metadata_directory(directory)?;
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(BlockStats {
            blocks: 0,
            stored_bytes: 0,
            logical_bytes: 0,
            history_count: 0,
            next_before: None,
            versions: vec![],
        });
    }
    let mut db = open(&state)?;
    let tx = db.transaction()?;
    let (blocks, stored_bytes) = tx.query_row(
        "SELECT count(*),coalesce(sum(size),0) +
         (SELECT coalesce(sum(size),0) FROM versions JOIN plain_versions ON version=id WHERE name IS NOT NULL) FROM blocks",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let logical_bytes = tx.query_row(
        "SELECT (SELECT coalesce(sum(size),0) FROM versions)
        + (SELECT coalesce(sum(o.size*(1+coalesce(refs.extra,0))),0)
           FROM snapshot_entries e JOIN objects o ON e.object=o.hash
           LEFT JOIN (SELECT owner,count(*) AS extra FROM snapshot_aliases GROUP BY owner) refs
           ON refs.owner=e.snapshot)",
        [],
        |r| r.get(0),
    )?;
    let history_count = tx.query_row("SELECT count(*) FROM versions WHERE current=0", [], |r| {
        r.get(0)
    })?;
    let limit = if history_only { 50 } else { 500 };
    let sql = if history_only {
        "SELECT id,path,hash,size,recorded,current FROM versions
         WHERE current=0 AND id < ?1 ORDER BY id DESC LIMIT ?2"
    } else {
        "SELECT id,path,hash,size,recorded,current FROM versions
         WHERE id < ?1 ORDER BY current,id DESC LIMIT ?2"
    };
    let mut versions = tx
        .prepare(sql)?
        .query_map(
            params![before.unwrap_or(i64::MAX), i64::try_from(limit + 1)?],
            read_version_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_before = (history_only && versions.len() > limit).then(|| versions[limit - 1].id);
    versions.truncate(limit);
    Ok(BlockStats {
        blocks,
        stored_bytes,
        logical_bytes,
        history_count,
        next_before,
        versions,
    })
}

fn read_version_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Version> {
    Ok(Version {
        id: r.get(0)?,
        path: r.get(1)?,
        hash: r.get(2)?,
        size: r.get(3)?,
        recorded_ms: r.get(4)?,
        current: r.get(5)?,
    })
}

#[derive(Default, Serialize)]
pub struct FileHistory {
    pub history_count: i64,
    pub next_before: Option<i64>,
    pub versions: Vec<Version>,
}

/// Filter by the live file's family, not its name. This query only visits that
/// family and does not sum the entire block and snapshot store on every page.
pub fn file_history_page(directory: &Path, path: &str, before: Option<i64>) -> Result<FileHistory> {
    catalog::validate_path(path)?;
    let state = folder::metadata_directory(directory)?;
    if !state.join("blocks.sqlite3").is_file() {
        return Ok(FileHistory::default());
    }
    let mut db = open(&state)?;
    let tx = db.transaction()?;
    let family = tx.query_row(
        "SELECT family FROM versions JOIN version_family ON version=id WHERE current=1 AND path=?1",
        [path], |r| r.get::<_,i64>(0),
    ).optional()?;
    let Some(family) = family.or(online::family(&tx, path)?) else {
        return Ok(FileHistory::default());
    };
    let history_count = tx.query_row(
        "SELECT count(*) FROM version_family JOIN versions ON version=id
         WHERE family=?1 AND current=0 AND path=?2",
        params![family, path],
        |r| r.get(0),
    )?;
    let mut versions = tx.prepare(
        "SELECT id,path,hash,size,recorded,current FROM version_family JOIN versions ON version=id
         WHERE family=?1 AND current=0 AND path=?2 AND version<?3 ORDER BY version DESC LIMIT 51"
    )?.query_map(params![family,path,before.unwrap_or(i64::MAX)], read_version_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_before = (versions.len() > 50).then(|| versions[49].id);
    versions.truncate(50);
    Ok(FileHistory {
        history_count,
        next_before,
        versions,
    })
}

pub fn recover_copy(directory: &Path, id: i64) -> Result<String> {
    let state = folder::metadata_directory(directory)?;
    let mut db = open(&state)?;
    let tx = db.transaction()?;
    let path: String = tx
        .query_row(
            "SELECT path FROM versions WHERE id=?1 AND current=0",
            [id],
            |r| r.get(0),
        )
        .context("找不到此历史版本")?;
    catalog::validate_path(&path)?;
    crate::snapshots::publish_tree(id, &state, directory, |out| {
        let path = Path::new(&path);
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            out.create_dir_all(parent)?;
        }
        let mut file = out.open_with(
            path,
            cap_std::fs::OpenOptions::new().create_new(true).write(true),
        )?;
        read_version(&tx, id, &mut file)?;
        file.sync_all()?;
        Ok(())
    })
    .map_err(crate::snapshots::storage_error)
}

pub fn remove_history(directory: &Path, id: i64) -> Result<()> {
    let mut db = open(&folder::metadata_directory(directory)?)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure!(
        tx.execute("DELETE FROM versions WHERE id=?1 AND current=0", [id])? == 1,
        "只能清理历史版本"
    );
    gc(&tx)?;
    tx.commit()?;
    plain::cleanup(&db)
}

pub fn restore(directory: &Path, id: i64) -> Result<()> {
    restore_checked(directory, id, None)
}

pub fn restore_checked(directory: &Path, id: i64, expected: Option<&str>) -> Result<()> {
    restore_file(directory, id, expected, None)
}

fn restore_file(
    directory: &Path,
    id: i64,
    expected: Option<&str>,
    head: Option<i64>,
) -> Result<()> {
    let state = folder::metadata_directory(directory)?;
    let _guard = catalog::Catalog::lock_replication(&state)?;
    let root = Dir::open_ambient_dir(directory, ambient_authority())?;
    let mut db = open(&state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (path, current) = restore_target(&tx, id, expected, head)?;
    let (mut temp, slot) = folder::temporary_slot(&root, directory, "staging")?;
    read_version(&tx, id, temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    crate::network::prepare_target(&root, Path::new(&path))?;
    match root.symlink_metadata(&path) {
        Ok(meta) => ensure!(
            meta.is_file() && current.is_some() && folder::hash_file(&root, &path)? == current,
            "文件已被修改，请先同步再恢复"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    plain::archive(&tx, &path)?;
    tx.commit()?;
    root.rename(slot, &root, &path)?;
    Ok(())
}

fn restore_target(
    tx: &Connection,
    id: i64,
    expected: Option<&str>,
    head: Option<i64>,
) -> Result<(String, Option<String>)> {
    let (path, family) = tx.query_row(
        "SELECT path,family FROM versions LEFT JOIN version_family ON version=id WHERE id=?1 AND current=0",
        [id],|r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<i64>>(1)?)),
    ).context("找不到此历史版本")?;
    catalog::validate_path(&path)?;
    ensure!(
        expected.is_none_or(|p| p == path),
        "文件已改名，请重新查看版本"
    );
    let current = tx.query_row(
        "SELECT hash,family FROM versions LEFT JOIN version_family ON version=id WHERE path=?1 AND current=1",
        [&path], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<i64>>(1)?)),
    ).optional()?;
    if let Some(head) = head {
        let latest = tx
            .query_row(
                "SELECT id FROM versions WHERE path=?1 AND current=1",
                [&path],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        ensure!(latest == Some(head), "当前版本已更新，请刷新后重新比较");
    }
    if current.is_none() && online::has_link(tx, &path)? {
        ensure!(
            family.is_some() && family == online::family(tx, &path)?,
            "文件身份已变化，请恢复副本"
        );
    }
    if let Some((_, live)) = &current {
        ensure!(
            family.is_some() && family == *live,
            "无法确认此版本属于当前文件，请使用恢复副本"
        );
    }
    let current = current.map(|(hash, _)| hash);
    Ok((path, current))
}

impl crate::FolderReplica {
    pub fn restore_version(&self, id: i64, expected: &str) -> Result<()> {
        self.restore_version_at(id, expected, None)
    }

    pub fn restore_version_at(&self, id: i64, expected: &str, head: Option<i64>) -> Result<()> {
        let layout = self.storage_layout()?;
        ensure!(layout.rebuilding.is_none(), "请先完成重建");
        if layout.kind != Some(crate::StorageKind::Blocks) {
            return restore_file(&self.directory, id, Some(expected), head);
        }
        let state = folder::metadata_directory(&self.directory)?;
        let mut file = tempfile::tempfile_in(&state)?;
        let (path, current) = {
            let mut db = open(&state)?;
            let tx = db.transaction()?;
            let target = restore_target(&tx, id, Some(expected), head)?;
            read_version(&tx, id, &mut file)?;
            target
        };
        // Recheck the catalog revision after dropping the read transaction.
        self.commit_view_file(&path, current.as_deref(), file)?;
        Ok(())
    }
}
