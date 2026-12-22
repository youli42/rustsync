//! Local immutable file manifests, shared between pinned snapshots and trash.
//! Objects and working versions use the same block table, with independent lifetimes.
use crate::{blocks, catalog, folder, storage};
use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Serialize, Debug)]
pub struct Snapshot {
    pub id: i64,
    pub created_ms: i64,
    pub trash: bool,
    pub pending: bool,
    pub digest: String,
    pub files: i64,
    pub bytes: i64,
    pub first_path: String,
}

#[derive(Serialize, Debug)]
pub struct Page {
    pub items: Vec<Snapshot>,
    pub next_before: Option<i64>,
}

mod comparison;
pub use comparison::{Comparison, ComparisonPage, compare};

type Manifest = BTreeMap<String, (String, i64)>;

fn digest(files: &Manifest) -> Result<String> {
    let mut h = blake3::Hasher::new_derive_key("RustSync local file manifest v1");
    serde_json::to_writer(&mut h, files)?;
    Ok(h.finalize().to_hex().to_string())
}

fn manifest_owner(db: &Connection, id: i64) -> Result<i64> {
    // Verification can open an older database read-only before any migration.
    if !db.table_exists(None, "snapshot_aliases")? {
        return Ok(id);
    }
    let reference: Option<(i64, bool)> = db
        .query_row(
            "SELECT a.owner,
            owner.id IS NOT NULL AND owner.trash=0 AND child.trash=0
            AND owner.digest=child.digest
            AND NOT EXISTS(SELECT 1 FROM snapshot_aliases p WHERE p.snapshot=a.owner)
            AND NOT EXISTS(SELECT 1 FROM snapshot_entries e WHERE e.snapshot=a.snapshot)
         FROM snapshot_aliases a JOIN snapshots child ON child.id=a.snapshot
         LEFT JOIN snapshots owner ON owner.id=a.owner WHERE a.snapshot=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match reference {
        Some((owner, true)) => Ok(owner),
        Some((_, false)) => anyhow::bail!("快照 #{id} 的共享清单引用异常"),
        None => Ok(id),
    }
}

fn directory_manifest(db: &Connection, id: i64) -> Result<BTreeSet<String>> {
    if !db.table_exists(None, "snapshot_directories")? {
        return Ok(BTreeSet::new());
    }
    let paths = db
        .prepare("SELECT path FROM snapshot_directories WHERE snapshot=?1")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<BTreeSet<String>>>()?;
    for path in &paths {
        catalog::validate_path(path)?;
    }
    Ok(paths)
}

fn tree_digest(files: &Manifest, dirs: &BTreeSet<String>) -> Result<String> {
    if dirs.is_empty() {
        return digest(files);
    }
    let mut hash = blake3::Hasher::new_derive_key("RustSync local directory manifest v1");
    serde_json::to_writer(&mut hash, &(files, dirs))?;
    Ok(hash.finalize().to_string())
}

fn manifest(db: &Connection, id: i64) -> Result<Manifest> {
    let expected: String = db
        .query_row("SELECT digest FROM snapshots WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .context("找不到该记录")?;
    let sql = "SELECT path,object,size FROM snapshot_entries
        JOIN objects ON object=objects.hash WHERE snapshot=?1";
    let files: Manifest = db
        .prepare(sql)?
        .query_map([manifest_owner(db, id)?], |r| {
            Ok((r.get(0)?, (r.get(1)?, r.get(2)?)))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let dirs = directory_manifest(db, id)?;
    ensure!(
        (!files.is_empty() || !dirs.is_empty()) && tree_digest(&files, &dirs)? == expected,
        "快照清单校验失败"
    );
    for (path, (hash, size)) in &files {
        catalog::validate_path(path)?;
        catalog::validate_hash(hash)?;
        ensure!(*size >= 0, "快照文件大小无效");
    }
    Ok(files)
}

fn read_object(db: &Connection, hash: &str, size: i64, out: impl Write) -> Result<()> {
    let mut stmt = db.prepare_cached(
        "SELECT chunk,blocks.size,seq FROM object_parts
        LEFT JOIN blocks ON chunk=blocks.hash WHERE object=?1 ORDER BY seq",
    )?;
    blocks::read_parts(db, stmt.query([hash])?, hash, size, out)
}

pub(crate) fn verify(db: &Connection, report: &mut blocks::IntegrityReport) -> Result<()> {
    let mut issue = |error: anyhow::Error| {
        report.damaged += 1;
        if report.issues.len() < 20 {
            report.issues.push(format!("{error:#}"));
        }
    };
    // Every owner is verified below. Check each incoming reference, but do
    // not re-hash the same directory tree for each repeated observation.
    let mut query = db.prepare("SELECT id FROM snapshots")?;
    for id in query.query_map([], |r| r.get::<_, i64>(0))? {
        let id = id?;
        let check = manifest_owner(db, id).and_then(|owner| {
            if owner == id {
                manifest(db, id)?;
            }
            Ok(())
        });
        if let Err(e) = check {
            issue(e.context(format!("快照 #{id}")));
        }
    }
    let mut query = db.prepare("SELECT hash,size FROM objects")?;
    for row in query.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))? {
        let (hash, size) = row?;
        report.objects += 1;
        if let Err(e) = read_object(db, &hash, size, io::sink()) {
            issue(e.context(format!("快照文件 {hash}")));
        }
    }
    Ok(())
}

// A backup must fail visibly on unreadable files. The regular sync scanner
// intentionally tolerates transient errors, so it is unsuitable here.
fn scan(dir: &Dir, prefix: &str, files: &mut Manifest) -> Result<()> {
    for item in dir.entries()? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_str().context("文件名无法用 UTF-8 表示")?;
        if name.eq_ignore_ascii_case(".RustSync") {
            continue;
        }
        let path = format!("{prefix}{name}");
        catalog::validate_path(&path)?;
        let kind = item.file_type()?;
        if kind.is_dir() {
            scan(&dir.open_dir(name)?, &format!("{path}/"), files)?;
        } else if kind.is_file() {
            if catalog::needs_recall(&item.metadata()?) {
                continue;
            }
            let hash = folder::hash_file(dir, name)?.context("快照期间文件被移动")?;
            files.insert(path, (hash, i64::try_from(dir.metadata(name)?.len())?));
        } else {
            anyhow::bail!("无法为链接或特殊文件创建快照：{path}");
        }
    }
    Ok(())
}

fn import_object(db: &Connection, source: std::fs::File, hash: &str, size: i64) -> Result<()> {
    blocks::import(db, source, u64::try_from(size)?, hash, |seq, chunk, _| {
        db.execute(
            "INSERT INTO object_parts VALUES(?1,?2,?3)",
            params![hash, seq, chunk],
        )?;
        Ok(())
    })
}

fn save(state: &Path, root: &Dir, files: Manifest, trash: bool) -> Result<i64> {
    save_from(state, root, files, trash, None)
}

fn save_from(
    state: &Path,
    root: &Dir,
    files: Manifest,
    trash: bool,
    source: Option<&str>,
) -> Result<i64> {
    ensure!(!files.is_empty(), "本机目录没有可保存的文件");
    let mut db = blocks::open(state).map_err(storage_error)?;
    commit_manifest(&mut db, root, files, trash, source).map_err(storage_error)
}

pub(crate) fn storage_error(error: anyhow::Error) -> anyhow::Error {
    let full = error
        .downcast_ref::<rusqlite::Error>()
        .is_some_and(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull))
        || error.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            )
        });
    if full {
        error.context("写入空间不足，请检查可用空间或存储配额后重试")
    } else {
        error
    }
}

// Validate reused data before requesting the writer slot. The SQLite data
// version is connection-local and changes if another connection commits. If
// this happens, the caller performs a fresh import under the writer lock.
fn reuse_manifest(
    db: &mut Connection,
    root: &Dir,
    files: &Manifest,
    expected: &str,
) -> Result<Option<i64>> {
    let version: i64 = db.pragma_query_value(None, "data_version", |r| r.get(0))?;
    let owner: Option<i64> = db
        .query_row(
            "SELECT s.id FROM snapshots s WHERE s.digest=?1 AND s.trash=0
         AND NOT EXISTS (SELECT 1 FROM snapshot_aliases a WHERE a.snapshot=s.id)
         LIMIT 1",
            [expected],
            |r| r.get(0),
        )
        .optional()?;
    let Some(owner) = owner else { return Ok(None) };
    ensure!(manifest(db, owner)? == *files, "无法复用损坏的快照清单");
    let mut checked = std::collections::BTreeSet::new();
    for (hash, size) in files.values() {
        if checked.insert(hash) {
            read_object(db, hash, *size, io::sink())?;
        }
    }
    let mut check = Manifest::new();
    scan(root, "", &mut check)?;
    ensure!(check == *files, "保存期间目录发生变化，请重试");
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let latest: i64 = tx.pragma_query_value(None, "data_version", |r| r.get(0))?;
    if latest != version {
        return Ok(None);
    }
    tx.execute(
        "INSERT INTO snapshots(created,trash,digest) VALUES(?1,0,?2)",
        params![i64::try_from(storage::now())?, expected],
    )?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO snapshot_aliases(snapshot,owner) VALUES(?1,?2)",
        params![id, owner],
    )?;
    tx.commit()?;
    Ok(Some(id))
}

fn commit_manifest(
    db: &mut Connection,
    root: &Dir,
    files: Manifest,
    trash: bool,
    source: Option<&str>,
) -> Result<i64> {
    let fingerprint = digest(&files)?;
    if !trash && let Some(id) = reuse_manifest(db, root, &files, &fingerprint)? {
        return Ok(id);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO snapshots(created,trash,digest) VALUES(?1,?2,?3)",
        params![i64::try_from(storage::now())?, trash, fingerprint],
    )?;
    let id = tx.last_insert_rowid();
    let mut checked = std::collections::BTreeSet::new();
    for (path, (hash, size)) in &files {
        catalog::validate_path(path)?;
        let source_path = source.unwrap_or(path);
        ensure!(
            root.canonicalize(source_path)? == Path::new(source_path)
                && root.symlink_metadata(source_path)?.is_file(),
            "文件路径发生变化"
        );
        if checked.insert(hash) {
            let new = tx.execute(
                "INSERT INTO objects(hash,size) VALUES(?1,?2) ON CONFLICT(hash) DO NOTHING",
                params![hash, size],
            )?;
            if new == 1 {
                import_object(&tx, root.open(source_path)?.into_std(), hash, *size)?;
            } else {
                read_object(&tx, hash, *size, io::sink())?;
            }
        }
        tx.prepare_cached("INSERT INTO snapshot_entries VALUES(?1,?2,?3)")?
            .execute(params![id, path, hash])?;
    }
    ensure!(manifest(&tx, id)? == files, "快照写入不完整");
    if !trash {
        let mut check = Manifest::new();
        scan(root, "", &mut check)?;
        ensure!(check == files, "保存期间目录发生变化，请重试");
    }
    tx.commit()?;
    Ok(id)
}

// A packed working tree is a set of immutable manifests. Pin their
// existing chunks directly, with the same independent lifetime as a snapshot.
pub(crate) fn packed_snapshot(state: &Path, deleted: Option<(&str, &str)>) -> Result<i64> {
    let local = catalog::Catalog::open(state)?.resident_files()?;
    let mut db = blocks::open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = insert_packed(&tx, local, deleted, &BTreeSet::new())?;
    tx.commit()?;
    Ok(id)
}

// One transaction for the entire reviewed set. A corrupt last file must not
// leave an incomplete set of trash entries or a partially published batch.
pub(crate) fn backup_view_deletes(
    state: &Path,
    files: &BTreeMap<String, String>,
    dirs: &BTreeSet<String>,
) -> Result<()> {
    let mut db = blocks::open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Keep each reviewed top-level folder recoverable as one complete tree.
    for path in dirs {
        if path
            .rsplit_once('/')
            .is_some_and(|(parent, _)| dirs.contains(parent))
        {
            continue;
        }
        let prefix = format!("{path}/");
        let mut subtree = BTreeSet::from([path.clone()]);
        subtree.extend(
            dirs.range(prefix.clone()..)
                .take_while(|p| p.starts_with(&prefix))
                .cloned(),
        );
        let children = files
            .range(prefix.clone()..)
            .take_while(|(p, _)| p.starts_with(&prefix))
            .map(|(p, h)| (p.clone(), h.clone()));
        insert_packed(&tx, children, None, &subtree)?;
    }
    for (path, hash) in files {
        if path
            .rsplit_once('/')
            .is_some_and(|(parent, _)| dirs.contains(parent))
        {
            continue;
        }
        insert_packed(
            &tx,
            std::iter::once((path.clone(), hash.clone())),
            Some((path, hash)),
            &BTreeSet::new(),
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn insert_packed(
    tx: &Connection,
    local: impl IntoIterator<Item = (String, String)>,
    deleted: Option<(&str, &str)>,
    dirs: &BTreeSet<String>,
) -> Result<i64> {
    let mut files = Manifest::new();
    let mut ids = BTreeMap::new();
    for (path, hash) in local {
        if deleted.is_some_and(|(p, h)| p != path || h != hash) {
            continue;
        }
        catalog::validate_path(&path)?;
        let (version,size)=tx.query_row("SELECT id,size FROM versions WHERE current=1 AND path=?1 AND hash=?2 AND id NOT IN (SELECT version FROM plain_versions)",params![path,hash],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?))).with_context(||format!("缺少本机分块版本：{path}"))?;
        ids.insert(hash.clone(), version);
        files.insert(path, (hash, size));
    }
    ensure!(
        !files.is_empty() || !dirs.is_empty(),
        "本机没有可保存的分块文件"
    );
    tx.execute(
        "INSERT INTO snapshots(created,trash,digest) VALUES(?1,?2,?3)",
        params![
            storage::now() as i64,
            deleted.is_some() || !dirs.is_empty(),
            tree_digest(&files, dirs)?
        ],
    )?;
    let id = tx.last_insert_rowid();
    for path in dirs {
        tx.execute(
            "INSERT INTO snapshot_directories VALUES(?1,?2)",
            params![id, path],
        )?;
    }
    for (path, (hash, size)) in &files {
        if tx.execute(
            "INSERT OR IGNORE INTO objects(hash,size) VALUES(?1,?2)",
            params![hash, size],
        )? == 1
        {
            tx.execute("INSERT INTO object_parts(object,seq,chunk) SELECT ?1,seq,hash FROM parts WHERE version=?2",params![hash,ids[hash]])?;
        }
        read_object(tx, hash, *size, io::sink())?;
        tx.execute(
            "INSERT INTO snapshot_entries VALUES(?1,?2,?3)",
            params![id, path, hash],
        )?;
    }
    ensure!(manifest(tx, id)? == files, "快照清单不完整");
    Ok(id)
}

/// Captures only regular files present on this device. No network reads.
pub fn create(directory: &Path) -> Result<i64> {
    let state = folder::metadata_directory(directory)?;
    if state.join("index.sqlite3").is_file()
        && storage::Storage::load(&state)?.kind == Some(crate::StorageKind::Blocks)
    {
        return packed_snapshot(&state, None);
    }
    let root = Dir::open_ambient_dir(directory, ambient_authority())?;
    let mut files = Manifest::new();
    scan(&root, "", &mut files)?;
    save(&state, &root, files, false)
}

pub(crate) fn recycle_cached(state: &Path, entry: &catalog::FileEntry) -> Result<()> {
    let cache = Dir::open_ambient_dir(state.join("cache"), ambient_authority())?;
    let files = Manifest::from([(
        entry.path.clone(),
        (entry.hash.clone(), i64::try_from(entry.size)?),
    )]);
    save_from(state, &cache, files, true, Some(&entry.hash))?;
    Ok(())
}

pub(crate) fn recycle(state: &Path, root: &Dir, path: &str, expected: &str) -> Result<()> {
    let size = i64::try_from(root.symlink_metadata(path)?.len())?;
    let files = Manifest::from([(path.to_owned(), (expected.to_owned(), size))]);
    let id = save(state, root, files, true)?;
    detach(state, root, path, expected, id)?;
    finish_pending(state, id)
}

fn pending_name(id: i64) -> String {
    format!("pending-delete-{id}")
}

fn pending_file(state: &Path, id: i64) -> Result<Option<Dir>> {
    let path = state.join(pending_name(id));
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        meta => ensure!(
            meta?.is_dir() && path.canonicalize()? == path,
            "暂存目录异常"
        ),
    }
    let slot = Dir::open_ambient_dir(&path, ambient_authority())?;
    match slot.symlink_metadata("original") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        meta => {
            ensure!(
                meta?.is_file() && slot.canonicalize("original")? == Path::new("original"),
                "暂存文件异常"
            );
            Ok(Some(slot))
        }
    }
}

fn trash_entry(tx: &Connection, id: i64) -> Result<(String, String, i64)> {
    let mut files = manifest(tx, id)?;
    ensure!(
        files.len() == 1
            && tx.query_row("SELECT trash FROM snapshots WHERE id=?1", [id], |r| r
                .get::<_, bool>(0))?,
        "无效的回收站记录"
    );
    let (path, (hash, size)) = files.pop_first().context("回收站记录为空")?;
    Ok((path, hash, size))
}

// Only detach after the backup commits. A second write transaction excludes
// concurrent removal, including another process operating on this repository.
fn detach(state: &Path, root: &Dir, path: &str, expected: &str, id: i64) -> Result<()> {
    let mut db = blocks::open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (saved, hash, _) = trash_entry(&tx, id)?;
    ensure!(
        saved == path && hash == expected,
        "删除前回收站记录发生变化"
    );
    ensure!(
        root.symlink_metadata(path)?.is_file() && root.canonicalize(path)? == Path::new(path),
        "删除目标类型或路径发生变化，已取消移动"
    );
    let relative = Path::new(".RustSync").join(pending_name(id));
    root.create_dir(&relative)?;
    if let Err(error) = root.rename(path, root, relative.join("original")) {
        let _ = root.remove_dir(&relative);
        return Err(error.into());
    }
    tx.commit()?;
    Ok(())
}

// A crash at any point leaves either the original, a discoverable staging
// file or the verified trash object. Never replay a removal at the live path.
fn finish_pending(state: &Path, id: i64) -> Result<()> {
    let mut db = blocks::open(state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (_, hash, size) = trash_entry(&tx, id)?;
    let slot = pending_file(state, id)?.context("没有待核验的暂存文件")?;
    read_object(&tx, &hash, size, io::sink()).context("回收站内容校验失败，已保留暂存文件")?;
    ensure!(
        folder::hash_file(&slot, "original")?.as_ref() == Some(&hash),
        "文件在删除时发生变化，已保留在 {}。请在回收站保全暂存文件",
        state.join(pending_name(id)).display()
    );
    blocks::files::sync_manifest(&tx, "SELECT chunk FROM object_parts WHERE object=?1", &hash)?;
    slot.remove_file("original")?;
    drop(slot);
    let _ = std::fs::remove_dir(state.join(pending_name(id)));
    tx.commit()?;
    Ok(())
}

/// Import an interrupted deletion without touching a newer working copy.
pub fn rescue(directory: &Path, id: i64) -> Result<i64> {
    let state = folder::metadata_directory(directory)?;
    let db = blocks::open(&state)?;
    let (path, old_hash, size) = trash_entry(&db, id)?;
    let slot = pending_file(&state, id)?.context("没有待核验的暂存文件")?;
    let hash = folder::hash_file(&slot, "original")?.context("暂存文件不可用")?;
    if hash == old_hash {
        // Never release the last verified copy until the rebuilt manifest
        // has committed. A failed rebuild leaves the original manifest intact.
        if read_object(&db, &hash, size, io::sink()).is_err() {
            let mut db = blocks::open(&state)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (_, expected, bytes) = trash_entry(&tx, id)?;
            ensure!(expected == hash && bytes == size, "回收站内容已改变");
            tx.execute("DELETE FROM object_parts WHERE object=?1", [&hash])?;
            import_object(&tx, slot.open("original")?.into_std(), &hash, size)?;
            read_object(&tx, &hash, size, io::sink())?;
            blocks::gc(&tx)?;
            tx.commit()?;
            blocks::files::cleanup(&db)?;
        }
        drop(slot);
        finish_pending(&state, id)?;
        return Ok(id);
    }
    // Use the original relative path for the incoming object. If anything
    // fails, leave the slot intact for a later retry.
    let size = i64::try_from(slot.symlink_metadata("original")?.len())?;
    let files = Manifest::from([(path, (hash.clone(), size))]);
    let saved = save_from(&state, &slot, files, true, Some("original"))?;
    let mut db = blocks::open(&state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (_, saved_hash, saved_size) = trash_entry(&tx, saved)?;
    ensure!(saved_hash == hash && saved_size == size, "保全记录不匹配");
    read_object(&tx, &hash, size, io::sink())?;
    ensure!(
        folder::hash_file(&slot, "original")?.as_ref() == Some(&hash),
        "暂存文件已改变，请重新核验"
    );
    blocks::files::sync_manifest(&tx, "SELECT chunk FROM object_parts WHERE object=?1", &hash)?;
    slot.remove_file("original")?;
    drop(slot);
    let _ = std::fs::remove_dir(state.join(pending_name(id)));
    tx.commit()?;
    Ok(saved)
}

pub fn list(directory: &Path, trash: bool, before: Option<i64>) -> Result<Page> {
    let state = folder::metadata_directory(directory)?;
    let db = blocks::open(&state)?;
    let sql = "WITH page AS (
         SELECT s.*, coalesce(a.owner,s.id) AS root FROM snapshots s
         LEFT JOIN snapshot_aliases a ON a.snapshot=s.id
         WHERE s.trash=?1 AND s.id<?2 ORDER BY s.id DESC LIMIT 51
    ), totals AS (
         SELECT e.snapshot,count(*) AS files,sum(o.size) AS bytes,min(e.path) AS first_path
         FROM snapshot_entries e JOIN objects o ON o.hash=e.object
         WHERE e.snapshot IN (SELECT root FROM page) GROUP BY e.snapshot
    )
    SELECT p.id,p.created,p.trash,p.digest,coalesce(t.files,0),coalesce(t.bytes,0),coalesce((SELECT min(d.path)||'/' FROM snapshot_directories d WHERE d.snapshot=p.root),t.first_path,'')
    FROM page p LEFT JOIN totals t ON t.snapshot=p.root ORDER BY p.id DESC";
    let mut items = db
        .prepare(sql)?
        .query_map(params![trash, before.unwrap_or(i64::MAX)], |r| {
            Ok(Snapshot {
                id: r.get(0)?,
                created_ms: r.get(1)?,
                trash: r.get(2)?,
                digest: r.get(3)?,
                files: r.get(4)?,
                bytes: r.get(5)?,
                first_path: r.get(6)?,
                pending: false,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if trash {
        for item in &mut items {
            // Still allow recovery of the saved version if the slot itself is damaged.
            item.pending = !matches!(pending_file(&state, item.id), Ok(None));
        }
    }
    let next_before = (items.len() > 50).then(|| items[49].id);
    items.truncate(50);
    Ok(Page { items, next_before })
}

pub fn remove(directory: &Path, id: i64) -> Result<()> {
    let state = folder::metadata_directory(directory)?;
    let mut db = blocks::open(&state)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure!(
        pending_file(&state, id)?.is_none(),
        "请先保全回收站暂存文件"
    );
    remove_record(&tx, id)?;
    tx.commit()?;
    blocks::files::cleanup(&db)
}

fn remove_record(tx: &rusqlite::Transaction<'_>, id: i64) -> Result<()> {
    // Transfer ownership within one transaction. Aliases never form chains.
    let successor: Option<i64> = tx
        .query_row(
            "SELECT snapshot FROM snapshot_aliases WHERE owner=?1 ORDER BY snapshot LIMIT 1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    let shared = successor.is_some() || manifest_owner(tx, id)? != id;
    if let Some(next) = successor {
        ensure!(manifest_owner(tx, next)? == id, "无法转移损坏的快照清单");
        tx.execute("DELETE FROM snapshot_aliases WHERE snapshot=?1", [next])?;
        tx.execute(
            "UPDATE snapshot_entries SET snapshot=?1 WHERE snapshot=?2",
            params![next, id],
        )?;
        tx.execute(
            "UPDATE snapshot_aliases SET owner=?1 WHERE owner=?2",
            params![next, id],
        )?;
        manifest(tx, next)?;
    }
    ensure!(
        tx.execute("DELETE FROM snapshots WHERE id=?1", [id])? == 1,
        "未找到快照或回收站记录"
    );
    if !shared {
        blocks::gc(tx)?;
    }

    Ok(())
}

/// Publish a complete verified tree in one rename. Never replace a working file.
pub fn recover(directory: &Path, id: i64) -> Result<String> {
    recover_selection(directory, id, None)
}

pub fn recover_selection(directory: &Path, id: i64, selection: Option<&str>) -> Result<String> {
    let state = folder::metadata_directory(directory)?;
    materialize(&state, id, selection, &state, directory)
}

/// The caller selects a destination using a native picker. Reject all RustSync
/// trees, including nested paths reached through symlinks and inactive shares.
pub fn export(
    directory: &Path,
    id: i64,
    selection: Option<&str>,
    destination: &Path,
) -> Result<String> {
    let state = folder::metadata_directory(directory)?;
    let destination = export_directory(destination)?;
    materialize(&state, id, selection, &destination, &destination)
}

pub(crate) fn export_directory(destination: &Path) -> Result<PathBuf> {
    let destination = destination.canonicalize()?;
    ensure!(destination.is_dir(), "请选择现有文件夹");
    for ancestor in destination.ancestors() {
        match ancestor.join(".RustSync").symlink_metadata() {
            Ok(_) => anyhow::bail!("请在 RustSync 共享目录之外选择导出位置"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(destination)
}

#[derive(Serialize, Debug)]
pub struct Entry {
    pub path: String,
    pub size: i64,
    pub hash: String,
}

pub fn entries(directory: &Path, id: i64, after: Option<&str>) -> Result<Vec<Entry>> {
    let mut db = blocks::open(&folder::metadata_directory(directory)?)?;
    let tx = db.transaction()?;
    // The composite primary key makes paging independent of the number of
    // earlier rows. Recovery still checks the complete manifest before writing.
    tx.query_row("SELECT 1 FROM snapshots WHERE id=?1", [id], |_| Ok(()))
        .context("找不到该快照")?;
    let rows = tx
        .prepare(
            "SELECT path,size,object FROM snapshot_entries JOIN objects ON object=objects.hash
         WHERE snapshot=?1 AND path>?2 ORDER BY path LIMIT 51",
        )?
        .query_map(
            params![manifest_owner(&tx, id)?, after.unwrap_or("")],
            |r| {
                Ok(Entry {
                    path: r.get(0)?,
                    size: r.get(1)?,
                    hash: r.get(2)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for entry in &rows {
        catalog::validate_path(&entry.path)?;
        catalog::validate_hash(&entry.hash)?;
        ensure!(entry.size >= 0, "快照文件大小无效");
    }
    Ok(rows)
}

fn materialize(
    state: &Path,
    id: i64,
    selection: Option<&str>,
    staging: &Path,
    destination: &Path,
) -> Result<String> {
    let mut db = blocks::open(state)?;
    let tx = db.transaction()?;
    let mut files = manifest(&tx, id)?;
    if let Some(path) = selection {
        let object = files.remove(path).context("所选文件不在此快照中")?;
        files = Manifest::from([(path.to_string(), object)]);
    }
    publish_tree(id, staging, destination, |out| {
        if selection.is_none() {
            for path in directory_manifest(&tx, id)? {
                out.create_dir_all(path)?;
            }
        }
        for (path, (hash, size)) in files {
            let path = Path::new(&path);
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                out.create_dir_all(parent)?;
            }
            let mut file = out.open_with(
                path,
                cap_std::fs::OpenOptions::new().create_new(true).write(true),
            )?;
            read_object(&tx, &hash, size, &mut file)?;
            file.sync_all()?;
        }
        Ok(())
    })
    .map_err(storage_error)
}

// The destination only becomes visible after every file was verified and
// synced. On early return drop the directory handle before the temp guard.
pub(crate) fn publish_tree(
    id: i64,
    staging: &Path,
    destination: &Path,
    write: impl FnOnce(&Dir) -> Result<()>,
) -> Result<String> {
    let temp = tempfile::Builder::new()
        .prefix("restore-")
        .tempdir_in(staging)?;
    let out = Dir::open_ambient_dir(temp.path(), ambient_authority())?;
    write(&out)?;
    drop(out);
    let name = format!(
        "Recovered-{id}-{}",
        temp.path().file_name().unwrap().to_string_lossy()
    );
    let target = destination.join(&name);
    ensure!(!target.try_exists()?, "恢复目录已存在");
    std::fs::rename(temp.path(), target)?;
    let _ = temp.keep();
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    // An actual process exit skips Rust destructors and SQLite rollback.
    // Always create a fresh subdirectory, even in the child process.
    #[cfg(not(target_os = "android"))]
    #[test]
    fn uncommitted_owner_transfer_recovers_after_process_exit() -> Result<()> {
        const CHILD: &str = "RUSTSYNC_TEST_SNAPSHOT_CRASH";
        const NAME: &str = "interrupted-handoff";
        if std::env::var_os(CHILD).is_some() {
            fs::create_dir(NAME)?;
            let dir = Path::new(NAME);
            fs::write(dir.join("letter"), "keep both references")?;
            let first = create(dir)?;
            create(dir)?;
            let mut db = blocks::open(&folder::metadata_directory(dir)?)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            remove_record(&tx, first)?;
            tx.cache_flush()?;
            std::process::exit(94);
        }
        let temp = tempfile::tempdir()?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "snapshots::tests::uncommitted_owner_transfer_recovers_after_process_exit",
            ])
            .current_dir(temp.path())
            .env(CHILD, "1")
            .status()?;
        assert_eq!(status.code(), Some(94));
        let dir = temp.path().join(NAME);
        assert!(dir.join(".RustSync/blocks.sqlite3-journal").is_file());
        let page = list(&dir, false, None)?;
        assert_eq!(page.items.len(), 2);
        for saved in page.items {
            assert_eq!(saved.files, 1);
            let copy = dir.join(recover(&dir, saved.id)?);
            assert_eq!(fs::read(copy.join("letter"))?, b"keep both references");
        }
        assert_eq!(blocks::verify(&dir)?.damaged, 0);
        Ok(())
    }

    #[test]
    fn full_database_rolls_back_the_whole_snapshot_and_allows_retry() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        fs::write(dir.join("a"), b"stable")?;
        let original = create(dir)?;
        let state = folder::metadata_directory(dir)?;
        let root = Dir::open_ambient_dir(dir, ambient_authority())?;
        let mut db = blocks::open(&state)?;
        let pages: i64 = db.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        db.pragma_update(None, "max_page_count", pages)?;
        fs::write(dir.join("a"), b"new edit")?;
        // Fill metadata pages with distinct chunk references, independent of body storage.
        let mut bytes = vec![0; 6 * 1024 * 1024];
        blake3::Hasher::new().finalize_xof().fill(&mut bytes);
        fs::write(dir.join("b"), &bytes)?;
        let mut files = Manifest::new();
        scan(&root, "", &mut files)?;
        let err = commit_manifest(&mut db, &root, files, false, None).unwrap_err();
        assert_eq!(
            err.downcast_ref::<rusqlite::Error>()
                .unwrap()
                .sqlite_error_code(),
            Some(rusqlite::ErrorCode::DiskFull)
        );
        assert!(storage_error(err).to_string().contains("空间不足"));
        drop(db);
        assert_eq!(list(dir, false, None)?.items.len(), 1);
        let hash = blake3::hash(b"new edit").to_string();
        assert!(
            !state
                .join("blocks")
                .join(&hash[..2])
                .join(&hash[2..])
                .exists()
        );
        let report = blocks::verify(dir)?;
        assert_eq!(
            (
                report.blocks,
                report.objects,
                report.orphan_blocks,
                report.damaged
            ),
            (1, 1, 0, 0)
        );
        assert_eq!(fs::read(dir.join("a"))?, b"new edit");
        assert_eq!(fs::metadata(dir.join("b"))?.len(), bytes.len() as u64);
        create(dir)?;
        let recovered = dir.join(recover(dir, original)?);
        assert_eq!(fs::read(recovered.join("a"))?, b"stable");
        assert!(!recovered.join("b").exists());
        Ok(())
    }

    #[test]
    fn failed_restore_cleans_staging_and_leaves_existing_files_intact() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dest = temp.path();
        fs::write(dest.join("doc"), "current")?;
        let err = publish_tree(77, dest, dest, |out| {
            out.write("doc", b"older")?;
            out.write("partial", b"incomplete")?;
            Err(io::Error::from(io::ErrorKind::StorageFull).into())
        })
        .unwrap_err();
        assert!(storage_error(err).to_string().contains("空间不足"));
        assert_eq!(fs::read_dir(dest)?.count(), 1);
        assert_eq!(fs::read(dest.join("doc"))?, b"current");
        Ok(())
    }

    fn setup() -> Result<(tempfile::TempDir, std::path::PathBuf, Dir, i64, String)> {
        let dir = tempfile::tempdir()?;
        let state = folder::metadata_directory(dir.path())?;
        let root = Dir::open_ambient_dir(dir.path(), ambient_authority())?;
        fs::write(dir.path().join("file"), "first")?;
        let hash = folder::hash_file(&root, "file")?.unwrap();
        let id = save(
            &state,
            &root,
            Manifest::from([("file".into(), (hash.clone(), 5))]),
            true,
        )?;
        Ok((dir, state, root, id, hash))
    }

    #[test]
    fn deleted_backup_cannot_trigger_a_later_unlink() -> Result<()> {
        let (dir, state, root, id, hash) = setup()?;
        remove(dir.path(), id)?;
        assert!(detach(&state, &root, "file", &hash, id).is_err());
        assert_eq!(fs::read(dir.path().join("file"))?, b"first");
        Ok(())
    }

    #[test]
    fn replacement_directory_is_never_detached() -> Result<()> {
        let (dir, state, root, id, hash) = setup()?;
        let path = dir.path().join("file");
        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        fs::write(path.join("new"), "unindexed")?;
        assert!(detach(&state, &root, "file", &hash, id).is_err());
        assert_eq!(fs::read(path.join("new"))?, b"unindexed");
        assert!(!list(dir.path(), true, None)?.items[0].pending);
        Ok(())
    }

    #[test]
    fn interrupted_detach_is_recoverable_and_never_replayed() -> Result<()> {
        let (dir, state, root, id, hash) = setup()?;
        detach(&state, &root, "file", &hash, id)?;
        drop(root);
        fs::write(dir.path().join("file"), "replacement")?;
        assert!(list(dir.path(), true, None)?.items[0].pending);
        assert!(remove(dir.path(), id).is_err());
        assert_eq!(rescue(dir.path(), id)?, id);
        assert!(!list(dir.path(), true, None)?.items[0].pending);
        assert!(rescue(dir.path(), id).is_err());
        let saved = dir.path().join(recover(dir.path(), id)?);
        assert_eq!(fs::read(saved.join("file"))?, b"first");
        assert_eq!(fs::read(dir.path().join("file"))?, b"replacement");
        Ok(())
    }

    #[test]
    fn late_edit_becomes_a_separate_trash_object_after_failed_import() -> Result<()> {
        let (dir, state, root, id, hash) = setup()?;
        fs::write(dir.path().join("file"), "late changes")?;
        detach(&state, &root, "file", &hash, id)?;
        assert!(finish_pending(&state, id).is_err());
        let db = blocks::open(&state)?;
        db.execute_batch(
            "CREATE TRIGGER failed_write BEFORE INSERT ON object_parts
           BEGIN SELECT RAISE(ABORT, 'simulated storage failure'); END;",
        )?;
        assert!(rescue(dir.path(), id).is_err());
        let slot = state.join(pending_name(id)).join("original");
        assert_eq!(fs::read(&slot)?, b"late changes");
        assert_eq!(list(dir.path(), true, None)?.items.len(), 1);
        db.execute_batch("DROP TRIGGER failed_write")?;
        let second = rescue(dir.path(), id)?;
        assert_ne!(second, id);
        assert!(!slot.exists());
        for (which, expected) in [(id, "first"), (second, "late changes")] {
            let copy = dir.path().join(recover(dir.path(), which)?);
            assert_eq!(fs::read_to_string(copy.join("file"))?, expected);
        }
        assert_eq!(blocks::verify(dir.path())?.orphan_blocks, 0);
        Ok(())
    }

    #[test]
    fn rescue_retries_shard_sync_before_unlinking_original() -> Result<()> {
        let (dir, state, root, id, hash) = setup()?;
        detach(&state, &root, "file", &hash, id)?;
        let shard = state.join("blocks").join(&hash[..2]);
        let chunk = shard.join(&hash[2..]);
        fs::remove_file(&chunk)?;
        for _ in 0..2 {
            blocks::files::fail_next_sync(&shard);
            let error = rescue(dir.path(), id).unwrap_err();
            assert!(format!("{error:#}").contains("injected shard sync failure"));
            assert_eq!(fs::read(&chunk)?, b"first");
            assert_eq!(
                fs::read(state.join(pending_name(id)).join("original"))?,
                b"first"
            );
        }
        assert_eq!(rescue(dir.path(), id)?, id);
        assert_eq!(
            fs::read(dir.path().join(recover(dir.path(), id)?).join("file"))?,
            b"first"
        );
        Ok(())
    }

    #[test]
    fn corrupt_backup_never_discards_the_only_intact_copy() -> Result<()> {
        let (dir, state, root, id, hash) = setup()?;
        detach(&state, &root, "file", &hash, id)?;
        let chunk = state.join("blocks").join(&hash[..2]).join(&hash[2..]);
        fs::write(&chunk, [255])?;
        assert_eq!(blocks::verify(dir.path())?.damaged, 1);
        assert!(finish_pending(&state, id).is_err());
        assert!(remove(dir.path(), id).is_err());
        let staged = state.join(pending_name(id)).join("original");
        assert_eq!(fs::read(&staged)?, b"first");
        let db = blocks::open(&state)?;
        db.execute_batch("CREATE TRIGGER fail_repair BEFORE INSERT ON object_parts BEGIN SELECT RAISE(ABORT,'write failed'); END;")?;
        assert!(rescue(dir.path(), id).is_err());
        assert_eq!(fs::read(&staged)?, b"first");
        // The manifest rolled back, but its original hash now has a verified body.
        assert_eq!(fs::read(&chunk)?, b"first");
        assert_eq!(blocks::verify(dir.path())?.damaged, 0);
        db.execute_batch("DROP TRIGGER fail_repair")?;
        fs::remove_file(&chunk)?;
        assert_eq!(blocks::verify(dir.path())?.damaged, 1);
        assert_eq!(rescue(dir.path(), id)?, id);
        assert!(!staged.exists());
        assert_eq!(blocks::verify(dir.path())?.damaged, 0);
        let restored = dir.path().join(recover(dir.path(), id)?);
        assert_eq!(fs::read(restored.join("file"))?, b"first");
        Ok(())
    }
}
